//! A disposable daemon that answers like signal-cli 0.14.10: accounts load on a targeted RPC
//! or event stream, and an unlinked account keeps its open stream.
use super::*;
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{Query, State},
    http::StatusCode as Status,
    response::{IntoResponse, Response as Reply},
    routing::{get, post},
};
use futures_util::stream;
use std::{
    collections::BTreeMap,
    sync::{
        Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};


const ACI: &str = "01234567-89ab-4def-8123-0123456789ab";
const NUMBER: &str = "+15550100";

/// Quick rechecks and retries. The silence limit stays long so a slow machine cannot trip it.
const FAST: Timing = Timing {
    request: Duration::from_secs(10),
    idle: Duration::from_secs(60),
    recheck: Duration::from_millis(60),
    retry: (Duration::from_millis(20), Duration::from_millis(80)),
};
/// Retries and rechecks only when asked, to tell a repair from the clock.
const MANUAL: Timing = Timing {
    recheck: Duration::from_secs(60),
    retry: (Duration::from_secs(60), Duration::from_secs(60)),
    ..FAST
};

#[derive(Default)]
struct Fixture {
    version: Mutex<String>,
    version_error: Mutex<bool>,
    rpc_reply: Mutex<Option<(&'static str, Value)>>,
    single: Mutex<bool>,
    /// Pad the version reply to exactly this many bytes.
    reply_len: Mutex<Option<usize>>,
    /// End every stream as soon as it opens.
    drops: Mutex<bool>,
    /// Answer the event stream's address with an ordinary page.
    page: Mutex<bool>,
    /// Accounts on disk, and the ones the daemon has loaded.
    linked: Mutex<bool>,
    number: Mutex<Option<&'static str>>,
    loaded: Mutex<bool>,
    streams: Mutex<Vec<mpsc::UnboundedSender<Bytes>>>,
    opened: AtomicUsize,
    resumed: Mutex<Option<String>>,
    lists: AtomicUsize,
    fail_list: Mutex<bool>,
    targeted: AtomicUsize,
    hold_version: Mutex<Option<Arc<Notify>>>,
    hold_send: Mutex<Option<Arc<Notify>>>,
    waiting: Notify,
    sent: Mutex<Vec<Value>>,
    uncertain: Mutex<bool>,
}

type Shared = State<Arc<Fixture>>;

async fn rpc(State(daemon): Shared, Json(request): Json<Value>) -> Reply {
    let mut reply = json!({"jsonrpc":"2.0","id":request["id"]});
    if request["method"] == "listAccounts" {
        daemon.lists.fetch_add(1, Ordering::SeqCst);
        if std::mem::take(&mut *daemon.fail_list.lock().unwrap()) {
            return Status::SERVICE_UNAVAILABLE.into_response();
        }
    }
    match request["method"].as_str().unwrap() {
        "version" if *daemon.version_error.lock().unwrap() => {
            reply["error"] = json!({"code":-32603,"message":"temporarily unavailable"});
        }
        "version" => {
            let gate = daemon.hold_version.lock().unwrap().take();
            if let Some(gate) = gate {
                daemon.waiting.notify_one();
                gate.notified().await;
            }
            if let Some(account) = request["params"].get("account") {
                assert_eq!(account, ACI);
                daemon.targeted.fetch_add(1, Ordering::SeqCst);
                if !*daemon.linked.lock().unwrap() {
                    reply["error"] = json!({"code":-32602,"message":"Account not found"});
                    return Json(reply).into_response();
                }
                *daemon.loaded.lock().unwrap() = true;
            }
            reply["result"] = json!({"version":*daemon.version.lock().unwrap()});
        }
        "listAccounts" if *daemon.single.lock().unwrap() => {
            reply["error"] = json!({"code":-32601,"message":"Method not implemented"});
        }
        "listAccounts" => {
            let mut accounts = vec![json!({"number":"+15550199","aci":Uuid::from_u128(7)})];
            if *daemon.loaded.lock().unwrap() {
                accounts.push(json!({"number":*daemon.number.lock().unwrap(),"aci":ACI}));
            }
            reply["result"] = json!(accounts);
        }
        "send" => {
            let params = &request["params"];
            daemon.sent.lock().unwrap().push(request.clone());
            let gate = daemon.hold_send.lock().unwrap().take();
            if let Some(gate) = gate {
                daemon.waiting.notify_one();
                gate.notified().await;
            }
            let timestamp = if *daemon.uncertain.lock().unwrap() {
                0
            } else {
                params["timestamp"].as_i64().unwrap()
            };
            reply["result"] = json!({"timestamp":timestamp,"results":[{
                "recipientAddress":{"uuid":params["recipient"][0]},"type":"SUCCESS"
            }]});
        }
        other => panic!("unexpected method {other}"),
    }
    let replacement = daemon.rpc_reply.lock().unwrap().clone();
    if let Some((method, value)) = replacement
        && request["method"] == method
    {
        reply = value;
        reply["id"] = request["id"].clone();
    }
    if let Some(len) = *daemon.reply_len.lock().unwrap() {
        reply["pad"] = json!("");
        reply["pad"] = json!("x".repeat(len - reply.to_string().len()));
    }
    Json(reply).into_response()
}

async fn events(State(daemon): Shared, Query(query): Query<BTreeMap<String, String>>, headers: axum::http::HeaderMap) -> Reply {
    *daemon.resumed.lock().unwrap() = headers.get("last-event-id").map(|v| v.to_str().unwrap().to_owned());
    assert_eq!(query["account"], ACI);
    if !*daemon.linked.lock().unwrap() {
        return Status::BAD_REQUEST.into_response();
    }
    *daemon.loaded.lock().unwrap() = true;
    if *daemon.page.lock().unwrap() {
        return Json(json!({"ok":true})).into_response();
    }
    daemon.opened.fetch_add(1, Ordering::SeqCst);
    let (sender, receiver) = mpsc::unbounded_channel::<Bytes>();
    sender.send(Bytes::from_static(b":\n")).unwrap();
    if !*daemon.drops.lock().unwrap() {
        daemon.streams.lock().unwrap().push(sender);
    }
    let body = stream::unfold(receiver, |mut receiver| async {
        let chunk = receiver.recv().await?;
        Some((Ok::<_, std::io::Error>(chunk), receiver))
    });
    ([("content-type", "text/event-stream")], Body::from_stream(body)).into_response()
}

impl Fixture {
    async fn start() -> (Arc<Self>, String, Server) {
        let daemon = Arc::new(Self::default());
        *daemon.number.lock().unwrap() = Some(NUMBER);
        *daemon.version.lock().unwrap() = "0.14.10".into();
        *daemon.linked.lock().unwrap() = true;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = serve(daemon.clone(), listener);
        (daemon, format!("http://{address}"), server)
    }

    fn say(&self, text: &'static str) {
        let streams = self.streams.lock().unwrap();
        streams.last().unwrap().send(Bytes::from_static(text.as_bytes())).unwrap();
    }

    /// Streams whose client is still connected.
    fn listening(&self) -> usize {
        self.streams.lock().unwrap().iter().filter(|stream| !stream.is_closed()).count()
    }

    fn number(&self) -> &'static str {
        self.number.lock().unwrap().unwrap_or(NUMBER)
    }

    fn unlink(&self) {
        *self.linked.lock().unwrap() = false;
        *self.loaded.lock().unwrap() = false;
    }
}

struct Server {
    daemon: Arc<Fixture>,
    stop: Arc<Notify>,
    task: JoinHandle<()>,
}

fn serve(daemon: Arc<Fixture>, listener: tokio::net::TcpListener) -> Server {
    let router = Router::new()
        .route("/api/v1/rpc", post(rpc))
        .route("/api/v1/events", get(events))
        .with_state(daemon.clone());
    let stop = Arc::new(Notify::new());
    let stopped = stop.clone();
    let task = tokio::spawn(async move {
        axum::serve(listener, router)
            .with_graceful_shutdown(async move { stopped.notified().await })
            .await
            .unwrap();
    });
    Server { daemon, stop, task }
}

impl Server {
    /// Close every connection, as a stopped daemon does. Loaded accounts are forgotten.
    async fn stop(self) {
        self.stop.notify_one();
        self.daemon.streams.lock().unwrap().clear();
        *self.daemon.loaded.lock().unwrap() = false;
        timeout(Duration::from_secs(10), self.task).await.unwrap().unwrap();
    }
}

struct Operator {
    link: Link,
    received: mpsc::Receiver<Received>,
}

fn connect(endpoint: &str, timing: Timing) -> Operator {
    let (sink, received) = mpsc::channel(16);
    let link = Link::with_timing(Device::new(endpoint, ACI).unwrap(), sink, timing).unwrap();
    Operator { link, received }
}

impl Operator {
    async fn until(&mut self, wanted: impl Fn(&Readiness) -> bool) -> Readiness {
        timeout(Duration::from_secs(10), async {
            loop {
                let state = self.link.state();
                if wanted(&state) {
                    return state;
                }
                self.link.changed().await.expect("the link is running");
            }
        })
        .await
        .unwrap_or_else(|_| panic!("still {:?}", self.link.state()))
    }

    async fn ready(&mut self) {
        self.until(|state| matches!(state, Readiness::Ready { .. })).await;
    }

    /// Read and discard the stream, so a full sink never holds the link back.
    fn drain(mut self) -> Self {
        let mut received = std::mem::replace(&mut self.received, mpsc::channel(1).1);
        tokio::spawn(async move { while received.recv().await.is_some() {} });
        self
    }

    async fn next(&mut self) -> Received {
        timeout(Duration::from_secs(10), self.received.recv()).await.unwrap().unwrap()
    }
}

#[test]
fn rpc_envelopes_preserve_well_formed_successes_and_errors() {
    for result in [Value::Null, json!({"version":"0.14.10"}), json!([])] {
        assert!(valid_rpc_reply(&json!({"jsonrpc":"2.0","id":"check","result":result}), "check"));
    }
    for code in [-32601, -32602, -32603] {
        let error = json!({"jsonrpc":"2.0","id":"check",
            "error":{"code":code,"message":"unavailable","data":{"detail":"private"}}});
        assert!(valid_rpc_reply(&error, "check"));
    }
}

#[test]
fn rpc_envelopes_reject_wrong_versions_ids_and_error_shapes() {
    for reply in [
        json!({"id":"check","result":{}}),
        json!({"jsonrpc":"1.0","id":"check","result":{}}),
        json!({"jsonrpc":null,"id":"check","result":{}}),
        json!({"jsonrpc":"2.0","id":"other","result":{}}),
        json!({"jsonrpc":"2.0","id":1,"result":{}}),
        json!({"jsonrpc":"2.0","id":null,"result":{}}),
        json!({"jsonrpc":"2.0","result":{}}),
        json!({"jsonrpc":"2.0","id":"check"}),
        json!({"jsonrpc":"2.0","id":"check","result":{},"error":{"code":-1,"message":"failed"}}),
        json!({"jsonrpc":"2.0","id":"check","result":null,"error":null}),
        json!({"jsonrpc":"2.0","id":"check","error":{"code":-32601}}),
        json!({"jsonrpc":"2.0","id":"check","error":{"message":"failed"}}),
        json!({"jsonrpc":"2.0","id":"check","error":{"code":-32601,"message":null}}),
        json!({"jsonrpc":"2.0","id":"check","error":{"code":"-32601","message":"failed"}}),
        json!({"jsonrpc":"2.0","id":"check","error":{"code":-32601.0,"message":"failed"}}),
        json!({"jsonrpc":"2.0","id":"check","error":{"code":false,"message":"failed"}}),
        json!({"jsonrpc":"2.0","id":"check","error":null}),
        json!([]),
    ] {
        assert!(!valid_rpc_reply(&reply, "check"), "{reply}");
    }
}

#[tokio::test]
async fn malformed_rpc_replies_never_open_the_receive_stream() {
    let version = json!({"version":"0.14.10"});
    let accounts = json!([{"aci":ACI,"number":NUMBER}]);
    for (method, reply) in [
        ("version", json!({"jsonrpc":"1.0","result":version})),
        ("version", json!({"result":version})),
        ("version", json!({"jsonrpc":"2.0","result":version,
            "error":{"code":-32603,"message":"private-daemon-detail"}})),
        ("listAccounts", json!({"jsonrpc":"1.0","result":accounts})),
        ("listAccounts", json!({"jsonrpc":"2.0","result":accounts,
            "error":{"code":-32603,"message":"private-daemon-detail"}})),
        ("listAccounts", json!({"jsonrpc":"2.0","error":{"code":-32601}})),
        ("listAccounts", json!({"error":{"code":-32601,"message":"private-daemon-detail"}})),
    ] {
        let (daemon, endpoint, _server) = Fixture::start().await;
        *daemon.rpc_reply.lock().unwrap() = Some((method, reply));
        let mut operator = connect(&endpoint, MANUAL);
        let state = operator.until(|state| *state != Readiness::Checking).await;
        assert_eq!(state, Readiness::DaemonUnavailable, "{method}");
        assert_eq!(daemon.opened.load(Ordering::SeqCst), 0, "{method}");
        assert!(!serde_json::to_string(&state).unwrap().contains("private-daemon-detail"));
        *daemon.rpc_reply.lock().unwrap() = None;
        operator.link.repair();
        operator.ready().await;
        assert_eq!(daemon.opened.load(Ordering::SeqCst), 1);
    }
}

#[tokio::test]
async fn each_state_is_told_apart_and_names_a_repair() {
    let vacant = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", listener.local_addr().unwrap())
    };
    let mut operator = connect(&vacant, MANUAL);
    let state = operator.until(|state| *state != Readiness::Checking).await;
    assert_eq!(state, Readiness::DaemonUnavailable);

    type Setup = fn(&Fixture);
    let cases: [(Setup, Readiness); 6] = [
        (|_| {}, Readiness::Ready { version: "0.14.10".into() }),
        (|daemon| *daemon.version.lock().unwrap() = "0.14.9".into(), Readiness::UnsupportedVersion { found: "0.14.9".into() }),
        (|daemon| *daemon.version.lock().unwrap() = "0.15.0".into(), Readiness::UnsupportedVersion { found: "0.15.0".into() }),
        (|daemon| *daemon.single.lock().unwrap() = true, Readiness::SingleAccountDaemon),
        (|daemon| *daemon.linked.lock().unwrap() = false, Readiness::AccountMissing),
        (|daemon| *daemon.page.lock().unwrap() = true, Readiness::DaemonUnavailable),
    ];
    let mut actions = vec![Readiness::StreamInterrupted.action()];
    for (setup, expected) in cases {
        let (daemon, endpoint, _server) = Fixture::start().await;
        setup(&daemon);
        let mut operator = connect(&endpoint, MANUAL);
        assert_eq!(operator.until(|state| *state != Readiness::Checking).await, expected);
        let ready = matches!(expected, Readiness::Ready { .. });
        // An account that is not confirmed never has its messages received.
        assert_eq!(daemon.opened.load(Ordering::SeqCst), usize::from(ready), "{expected:?}");
        assert_eq!(expected.action().is_none(), ready);
        let shown = serde_json::to_string(&expected).unwrap() + expected.action().unwrap_or_default();
        assert!(!shown.contains(ACI) && !shown.contains(NUMBER));
        if !matches!(&expected, Readiness::UnsupportedVersion { found } if found == "0.15.0") {
            actions.push(expected.action());
        }
    }
    let distinct: std::collections::BTreeSet<_> = actions.iter().collect();
    assert_eq!(distinct.len(), actions.len(), "every problem has its own instruction");
    assert_eq!(Readiness::Checking.action(), None);
}

#[tokio::test]
async fn unlink_restart_and_repair_never_add_a_second_listener() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let mut operator = connect(&endpoint, FAST);
    operator.ready().await;
    assert_eq!((daemon.opened.load(Ordering::SeqCst), daemon.listening()), (1, 1));

    // The daemon leaves the stream open when the phone removes the device.
    daemon.unlink();
    operator.until(|state| *state == Readiness::AccountMissing).await;
    *daemon.linked.lock().unwrap() = true;
    operator.ready().await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 2);

    // Asking for a repair while everything works keeps the current stream.
    for _ in 0..5 {
        operator.link.repair();
        sleep(Duration::from_millis(30)).await;
    }
    assert!(matches!(operator.link.state(), Readiness::Ready { .. }));
    assert_eq!((daemon.opened.load(Ordering::SeqCst), daemon.listening()), (2, 1));

    server.stop().await;
    operator.until(|state| *state == Readiness::DaemonUnavailable).await;
    let address = endpoint.strip_prefix("http://").unwrap();
    let listener = tokio::net::TcpListener::bind(address).await.unwrap();
    let _server = serve(daemon.clone(), listener);
    operator.ready().await;
    assert_eq!((daemon.opened.load(Ordering::SeqCst), daemon.listening()), (3, 1));
}

#[tokio::test]
async fn a_repair_checks_at_once_instead_of_waiting_for_the_next_retry() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    daemon.unlink();
    let mut operator = connect(&endpoint, MANUAL);
    operator.until(|state| *state == Readiness::AccountMissing).await;
    *daemon.linked.lock().unwrap() = true;
    operator.link.repair();
    operator.ready().await;

    // The same request while ready finds an account that has since gone.
    daemon.unlink();
    operator.link.repair();
    operator.until(|state| *state == Readiness::AccountMissing).await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn bytes_arrive_in_order_and_a_new_stream_is_marked() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let mut operator = connect(&endpoint, FAST);
    assert_eq!(operator.next().await, Received::Opened);
    assert_eq!(operator.next().await, Received::Bytes(b":\n".to_vec()));
    daemon.say("id:1\n");
    assert_eq!(operator.next().await, Received::Bytes(b"id:1\n".to_vec()));
    daemon.say("data:{}\n\n");
    assert_eq!(operator.next().await, Received::Bytes(b"data:{}\n\n".to_vec()));
    // A daemon that ends the stream halfway through an event.
    daemon.say("id:2\n");
    daemon.streams.lock().unwrap().clear();
    assert_eq!(operator.next().await, Received::Bytes(b"id:2\n".to_vec()));
    assert_eq!(operator.next().await, Received::Opened);
    operator.ready().await;
    assert_eq!(daemon.listening(), 1);
}

#[tokio::test]
async fn a_silent_stream_is_interrupted_and_reopened() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let silent = Timing { idle: Duration::from_millis(300), recheck: Duration::from_secs(60), ..FAST };
    let mut operator = connect(&endpoint, silent);
    operator.ready().await;
    // No keepalive follows, while the daemon still answers everything else.
    operator.until(|state| *state == Readiness::StreamInterrupted).await;
    operator.ready().await;
    assert!(daemon.opened.load(Ordering::SeqCst) >= 2);
}

#[tokio::test]
async fn closing_the_link_or_its_sink_stops_listening() {
    for close_sink in [false, true] {
        let (daemon, endpoint, _server) = Fixture::start().await;
        let mut operator = connect(&endpoint, MANUAL);
        operator.ready().await;
        let Operator { mut link, received } = operator;
        if close_sink {
            drop(received);
            timeout(Duration::from_secs(10), async { while link.changed().await.is_some() {} })
                .await
                .expect("the link ends with its sink");
        } else {
            drop(link);
        }
        timeout(Duration::from_secs(10), async {
            while daemon.listening() > 0 {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the stream closes");
    }
}

#[tokio::test]
async fn a_failed_rpc_check_recovers_without_replacing_the_receive_stream() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let mut operator = connect(&endpoint, MANUAL);
    operator.ready().await;
    assert_eq!(operator.next().await, Received::Opened);
    assert_eq!(operator.next().await, Received::Bytes(b":\n".to_vec()));

    *daemon.reply_len.lock().unwrap() = Some(MAX_REPLY + 1);
    operator.link.repair();
    operator.until(|state| *state == Readiness::DaemonUnavailable).await;
    daemon.say(": still connected\n");
    assert_eq!(operator.next().await, Received::Bytes(b": still connected\n".to_vec()));

    *daemon.reply_len.lock().unwrap() = None;
    *daemon.version.lock().unwrap() = "0.14.11".into();
    operator.link.repair();
    operator.ready().await;
    assert_eq!(operator.link.state(), Readiness::Ready { version: "0.14.11".into() });
    assert_eq!((daemon.opened.load(Ordering::SeqCst), daemon.listening()), (1, 1));

    *daemon.version_error.lock().unwrap() = true;
    operator.link.repair();
    operator.until(|state| *state == Readiness::DaemonUnavailable).await;
    daemon.say(": version check failed\n");
    assert_eq!(operator.next().await, Received::Bytes(b": version check failed\n".to_vec()));
    *daemon.version_error.lock().unwrap() = false;
    operator.link.repair();
    operator.ready().await;

    *daemon.version.lock().unwrap() = "0.14.9".into();
    operator.link.repair();
    operator.until(|state| matches!(state, Readiness::UnsupportedVersion { .. })).await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn an_open_stream_is_rechecked_at_its_interval_and_once_per_repair() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let mut operator = connect(&endpoint, MANUAL);
    operator.ready().await;
    sleep(Duration::from_millis(300)).await;
    assert_eq!(daemon.lists.load(Ordering::SeqCst), 2, "one listing on each side of opening the stream");
    operator.link.repair();
    sleep(Duration::from_millis(300)).await;
    assert_eq!(daemon.lists.load(Ordering::SeqCst), 3);

    let (daemon, endpoint, _server) = Fixture::start().await;
    let mut operator = connect(&endpoint, FAST);
    operator.ready().await;
    timeout(Duration::from_secs(10), async {
        while daemon.lists.load(Ordering::SeqCst) < 5 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("rechecks repeat");
}

#[tokio::test]
async fn a_stream_that_keeps_dropping_backs_off_and_one_that_lasted_retries_soon() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    *daemon.drops.lock().unwrap() = true;
    let slowing = Timing { retry: (Duration::from_millis(10), Duration::from_secs(30)), ..FAST };
    let _operator = connect(&endpoint, slowing).drain();
    sleep(Duration::from_millis(1500)).await;
    // Each wait is at least half of 10, 20, 40, 80, 160, 320, 640 and 1280 ms.
    let opened = daemon.opened.load(Ordering::SeqCst);
    assert!((2..=9).contains(&opened), "{opened} streams");

    // Grow the delay to its limit, then let one stream last that long.
    let limit = Duration::from_secs(2);
    let (daemon, endpoint, _server) = Fixture::start().await;
    *daemon.drops.lock().unwrap() = true;
    let mut operator = connect(&endpoint, Timing { retry: (Duration::from_millis(10), limit), ..FAST }).drain();
    timeout(Duration::from_secs(30), async {
        while daemon.opened.load(Ordering::SeqCst) < 9 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("retries continue");
    *daemon.drops.lock().unwrap() = false;
    operator.ready().await;
    timeout(Duration::from_secs(30), async {
        while daemon.listening() == 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("a lasting stream opens");
    sleep(limit + Duration::from_millis(100)).await;
    let before = daemon.opened.load(Ordering::SeqCst);
    daemon.streams.lock().unwrap().clear();
    let ended = Instant::now();
    while daemon.opened.load(Ordering::SeqCst) == before {
        assert!(ended.elapsed() < limit / 2, "a lasting stream resets the delay");
        sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn an_oversized_reply_is_not_read_as_a_ready_daemon() {
    // 256 KiB written out, so the test does not move with the constant.
    for (len, ready) in [(262_144, true), (262_145, false)] {
        let (daemon, endpoint, _server) = Fixture::start().await;
        *daemon.reply_len.lock().unwrap() = Some(len);
        let mut operator = connect(&endpoint, MANUAL);
        let state = operator.until(|state| *state != Readiness::Checking).await;
        assert_eq!(matches!(state, Readiness::Ready { .. }), ready, "{len}: {state:?}");
        assert_eq!(state == Readiness::DaemonUnavailable, !ready);
    }
}

#[test]
fn a_device_is_a_loopback_daemon_and_a_service_id() {
    for endpoint in ["http://127.0.0.1:8080", "http://localhost:8080/", "http://[::1]:8080"] {
        assert!(Device::new(endpoint, ACI).is_ok(), "{endpoint}");
    }
    for endpoint in [
        "https://127.0.0.1:8080",
        "http://192.168.1.5:8080",
        "http://signal.example:8080",
        "http://localhost.example:8080",
        "http://127.0.0.1:8080/api",
        "http://127.0.0.1:8080/?account=1",
        "http://127.0.0.1:8080/#here",
        "http://user@127.0.0.1:8080",
        "http://:secret@127.0.0.1:8080",
        "not an address",
    ] {
        assert!(Device::new(endpoint, ACI).is_err(), "{endpoint}");
    }
    for aci in ["", NUMBER, "00000000-0000-0000-0000-000000000000"] {
        assert!(Device::new("http://127.0.0.1:8080", aci).is_err(), "{aci}");
    }
    let shown = format!("{:?}", Device::new("http://127.0.0.1:8080", ACI).unwrap());
    assert!(shown.contains("127.0.0.1:8080") && !shown.contains(ACI));
}

#[test]
fn only_the_checked_release_series_is_supported() {
    for version in ["0.14.10", "0.14.11", "0.14.100"] {
        assert!(supported(version), "{version}");
    }
    for version in ["", "0.14.9", "0.14", "0.14.10-SNAPSHOT", "0.15.10", "1.0.0", "10.14.10", "0.14.+10", "0.14.15555550100", "0.14.10.1"] {
        assert!(!supported(version), "{version}");
    }
    assert_eq!(printable("0.13.24"), "0.13.24");
    assert_eq!(printable("99.99.999"), "99.99.999");
    for text in ["", "\u{202e}", "<b>1</b>", "0.14", "..", "+15555550100", "555.555.0100", "100.1.1", "1.100.1", "1.1.1000", ACI] {
        assert_eq!(printable(text), "unknown", "{text}");
    }
}

#[tokio::test]
async fn a_status_never_repeats_an_account_the_daemon_puts_in_its_version() {
    for leak in ["+15555550100", "555.555.0100", "0.14.15555550100", ACI] {
        let (daemon, endpoint, _server) = Fixture::start().await;
        *daemon.version.lock().unwrap() = leak.into();
        let mut operator = connect(&endpoint, MANUAL);
        let state = operator.until(|state| *state != Readiness::Checking).await;
        let shown = serde_json::to_string(&state).unwrap();
        assert_eq!(shown, r#"{"state":"unsupported_version","found":"unknown"}"#, "{leak}");
    }
}

#[tokio::test]
async fn a_full_sink_delays_neither_the_account_check_nor_a_repair() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let (sink, received) = mpsc::channel(1);
    let link = Link::with_timing(Device::new(&endpoint, ACI).unwrap(), sink, MANUAL).unwrap();
    let mut operator = Operator { link, received };
    operator.ready().await;
    // The mark fills the sink, so the first keepalive has nowhere to go and nobody reads.
    timeout(Duration::from_secs(10), async {
        while operator.received.is_empty() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the stream is marked");
    sleep(Duration::from_millis(100)).await;

    daemon.unlink();
    operator.link.repair();
    operator.until(|state| *state == Readiness::AccountMissing).await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 1, "no second stream");

    *daemon.linked.lock().unwrap() = true;
    operator.link.repair();
    operator.ready().await;
    assert_eq!((daemon.opened.load(Ordering::SeqCst), daemon.listening()), (2, 1));
    // What the first stream had already delivered still arrives, before the second one's mark.
    for _ in 0..2 {
        assert_eq!(operator.next().await, Received::Opened);
        assert_eq!(operator.next().await, Received::Bytes(b":\n".to_vec()));
    }
}

#[tokio::test]
async fn what_a_lost_stream_left_behind_is_delivered_while_disconnected() {
    let (daemon, endpoint, _server) = Fixture::start().await;
    let (sink, received) = mpsc::channel(1);
    let link = Link::with_timing(Device::new(&endpoint, ACI).unwrap(), sink, MANUAL).unwrap();
    let mut operator = Operator { link, received };
    operator.ready().await;
    sleep(Duration::from_millis(100)).await;
    daemon.unlink();
    operator.link.repair();
    operator.until(|state| *state == Readiness::AccountMissing).await;
    assert_eq!(operator.next().await, Received::Opened);
    assert_eq!(operator.next().await, Received::Bytes(b":\n".to_vec()));
    assert_eq!(operator.link.state(), Readiness::AccountMissing);
}

#[test]
fn retries_spread_between_half_and_the_whole_delay() {
    let delay = Duration::from_secs(8);
    let waits: std::collections::BTreeSet<_> = (0..64).map(|_| jittered(delay)).collect();
    assert!(waits.iter().all(|wait| (delay / 2..=delay).contains(wait)));
    assert!(waits.len() > 1);
}

mod profile;

mod owner {
    use crate::intake::{LinkedDevice, parse_envelope};
    use uuid::Uuid;
    use std::collections::HashSet;
    use mercury_engine::CancellationToken;
    use mercury_gateway_core::messaging::{
        AccessPolicy, Adapter, AdapterConfig, AdapterFactory, AdapterFuture, Advance,
        AttachmentManifest, CONTRACT_VERSION, Capabilities, ConnectionFailure, DeliveryIntent,
        DeliveryPart, DeliveryResult, Descriptor, Disposition, GatewayError, Ingress, MediaPurpose,
        PreparationFailure, RoomPolicy, SendAttempt, VerifiedAdapter, test_support,
    };
    use std::{sync::Arc, time::Duration};
    use tokio::sync::mpsc;

    #[derive(Clone)]
    pub(super) struct Fixture(pub(super) mpsc::UnboundedSender<Ingress>);

    impl AdapterFactory for Fixture {
        fn descriptor(&self) -> Descriptor {
            Descriptor {
                platform: "signal-fixture".into(),
                version: CONTRACT_VERSION,
                capabilities: Capabilities { attachments: true, ..Capabilities::TEXT },
            }
        }

        fn connect(&self, _: CancellationToken) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
            Box::pin(async {
                Ok(VerifiedAdapter { account: "linked".into(), adapter: Arc::new(self.clone()) })
            })
        }
    }

    impl Adapter for Fixture {
        fn listen(&self, ingress: Ingress, stop: CancellationToken) -> AdapterFuture<'_, ConnectionFailure> {
            Box::pin(async move {
                self.0.send(ingress).unwrap();
                stop.cancelled().await;
                ConnectionFailure::Stopped
            })
        }

        fn prepare(&self, _: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
            Err(PreparationFailure::Unsupported)
        }

        fn send(&self, _: SendAttempt, _: Ingress, _: CancellationToken) -> AdapterFuture<'_, DeliveryResult> {
            Box::pin(async { DeliveryResult::Rejected })
        }
    }

    #[tokio::test]
    async fn a_reopened_owner_deduplicates_both_sides_of_the_checkpoint() {
        let profile = tempfile::tempdir().unwrap();
        let model = test_support::Model::new().await;
        let local = LinkedDevice { aci: Uuid::from_u128(1), number: None, device: 2 };
        let peer = Uuid::from_u128(2);
        let direct = |ts| parse_envelope(local, &HashSet::new(), &serde_json::json!({
            "sourceUuid":peer.to_string(), "timestamp":ts, "dataMessage":{"message":"hello"}
        })).unwrap();
        let mut stored = None;
        for (prior, next) in [(None, 100), (Some(100), 200), (Some(200), 300)] {
            let (ready, mut connected) = mpsc::unbounded_channel();
            let config = AdapterConfig {
                name: "signal-fixture".into(),
                factory: Arc::new(Fixture(ready)),
                policy: AccessPolicy {
                    users: [format!("aci:{peer}"), format!("aci:{}", local.aci)].into_iter().collect(),
                    rooms: [("group1".into(), RoomPolicy::default())].into_iter().collect(),
                    ..Default::default()
                },
            };
            let gateway = model.gateway(profile.path(), vec![config]).await;
            let ingress = tokio::time::timeout(Duration::from_secs(10), connected.recv()).await.unwrap().unwrap();
            let note = parse_envelope(local, &HashSet::new(), &serde_json::json!({
                "sourceUuid":local.aci.to_string(), "sourceDevice":2,
                "syncMessage":{"sentMessage":{"timestamp":4,"destinationUuid":local.aci.to_string(),"message":"note"}}
            })).unwrap();
            let group = parse_envelope(local, &HashSet::new(), &serde_json::json!({
                "sourceUuid":peer.to_string(), "timestamp":5, "dataMessage":{
                    "message":"attached", "groupInfo":{"groupId":"group1"}, "attachments":[{"id":"one"}]
                }
            })).unwrap();
            let file = match stored.take() {
                Some(file) => file,
                None => {
                    let manifest = AttachmentManifest { name: "note.txt".into(), size: Some(5), sha256: None };
                    let grant = ingress.authorize_media(group.media_source(), manifest,
                        MediaPurpose::Attachment, Duration::from_secs(60)).await.unwrap();
                    ingress.stage_attachment(grant, || async { Ok(&b"hello"[..]) }).await.unwrap()
                }
            };
            stored = Some(file.clone());
            assert!(matches!(group.clone().submit(&ingress, vec![("wrong".into(), file.clone())], None).await, Err(GatewayError::Invalid)));
            for (event, files) in [(note, vec![]), (group, vec![("one".into(), file)])] {
                let accepted = event.submit(&ingress, files, None).await.unwrap();
                assert_eq!(accepted.receipts[0].disposition, Disposition::Accepted);
                assert_eq!(accepted.receipts[0].repeated, prior.is_some());
            }
            let stream = "receive".to_owned();
            let previous = ingress.checkpoint(stream.clone()).await.unwrap();
            assert_eq!(previous, prior.map(|n: i32| n.to_string()));
            if let Some(ts) = prior {
                let replay = direct(ts).submit(&ingress, vec![], None).await.unwrap();
                assert!(replay.receipts[0].repeated);
            }
            let advance = Advance { stream, previous, checkpoint: next.to_string() };
            let accepted = direct(next).submit(&ingress, vec![], Some(advance)).await.unwrap();
            assert_eq!(accepted.receipts[0].disposition, Disposition::Accepted);
            assert!(!accepted.receipts[0].repeated);
            let replay = direct(next).submit(&ingress, vec![], None).await.unwrap();
            assert!(replay.receipts[0].repeated);
            drop(ingress);
            gateway.shutdown().await.unwrap();
        }
    }
}

mod intake {
    use super::*;
    use super::owner::Fixture as Owner;
    use crate::intake::{LinkedDevice, parse_envelope};
    use mercury_gateway_core::messaging::{
        AccessPolicy, AdapterConfig, AttachmentManifest, Disposition, MediaPurpose, RoomPolicy,
        test_support,
    };
    use std::collections::HashSet;

    const PEER: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

    #[tokio::test]
    async fn protocol_only_frames_advance_without_starting_turns() {
        let (daemon, endpoint, server) = Fixture::start().await;
        let root = tempfile::tempdir().unwrap();
        let model = test_support::Model::new().await;
        let (ready, mut connected) = mpsc::unbounded_channel();
        let gateway = model.gateway(root.path(), vec![AdapterConfig {
            name: "signal-fixture".into(),
            factory: Arc::new(Owner(ready)),
            policy: AccessPolicy {
                users: [format!("aci:{PEER}")].into_iter().collect(),
                ..Default::default()
            },
        }]).await;
        let ingress = connected.recv().await.unwrap();
        let device = Device::new(&endpoint, ACI).unwrap();
        let stream = format!("receive:{}:{}:2", device.endpoint, ACI);
        let local = LinkedDevice { aci: Uuid::parse_str(ACI).unwrap(), number: Some(NUMBER), device: 2 };
        let (mut link, incoming) = Link::intake(device, local, ingress.clone()).await.unwrap();
        while !matches!(link.state(), Readiness::Ready { .. }) {
            link.changed().await.unwrap();
        }
        for (index, message) in [
            json!({"reaction":{"emoji":"👍","targetSentTimestamp":10}}),
            json!({"remoteDelete":{"timestamp":10}}),
            json!({"expiresInSeconds":60,"isExpirationUpdate":true}),
            json!({"message":" \n","attachments":[]}),
            json!({"quote":{"id":10,"authorUuid":PEER,"text":"earlier"}}),
            json!({"message":"hello"}),
            json!({"groupInfo":{"type":"UPDATE","groupId":"team"},"message":"changed","attachments":[{"id":"avatar"}]}),
        ].into_iter().enumerate() {
            let data = json!({"account":NUMBER,"envelope":{
                "sourceUuid":PEER,"timestamp":index + 1,"dataMessage":message
            }});
            let frame = format!("id: 50-{}\nevent: receive\ndata: {data}\n\n", index + 1);
            daemon.streams.lock().unwrap().last().unwrap().send(Bytes::from(frame)).unwrap();
        }
        daemon.say("id: 50-8\nevent: receive\ndata: [\n\n");
        let ordinary = AtomicUsize::new(0);
        let error = timeout(Duration::from_secs(20), incoming.run_matching(None, |_| {
            ordinary.fetch_add(1, Ordering::SeqCst);
            true
        }, HashSet::new, async |_| {
            anyhow::bail!("No attachments expected")
        })).await.unwrap().unwrap_err();
        assert!(error.to_string().contains("Malformed Signal event"));
        assert_eq!(ordinary.load(Ordering::SeqCst), 1);
        assert_eq!(ingress.checkpoint(stream).await.unwrap().as_deref(), Some("50-7"));
        timeout(Duration::from_secs(10), async {
            while model.requests().is_empty() {
                sleep(Duration::from_millis(10)).await;
            }
        }).await.unwrap();
        let requests = model.requests();
        assert_eq!(requests.len(), 1);
        assert!(requests[0].to_string().contains("hello"));
        drop(link);
        gateway.shutdown().await.unwrap();
        server.stop().await;
    }

    #[tokio::test]
    async fn a_failed_group_admission_replays_from_the_last_committed_frame() {
        timeout(Duration::from_secs(30), replay(false, 50))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_failed_first_frame_can_be_resumed() {
        timeout(Duration::from_secs(30), replay(true, 50))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_restarted_daemon_reports_a_gap_while_replaying_the_first_frame() {
        timeout(Duration::from_secs(30), replay(true, 51))
            .await
            .unwrap();
    }

    async fn replay(first: bool, retry_instance: u64) {
        let (daemon, url, server) = Fixture::start().await;
        let profile = tempfile::tempdir().unwrap();
        let model = test_support::Model::new().await;
        let local = LinkedDevice {
            aci: Uuid::parse_str(ACI).unwrap(),
            number: Some(NUMBER),
            device: 2,
        };
        let device = Device::new(&url, ACI).unwrap();
        let direct = json!({"sourceUuid":PEER, "timestamp":1, "dataMessage":{
            "message":"hello", "quote":{"id":98765,"authorUuid":ACI,"text":"earlier reply"}
        }});
        let note = json!({"sourceUuid":ACI, "sourceDevice":2,
            "syncMessage":{"sentMessage":{"timestamp":2,"destinationUuid":ACI,"message":"reminder"}}});
        let group = json!({"sourceUuid":PEER, "timestamp":3, "dataMessage":{
            "message":"attached", "groupInfo":{"groupId":"group1"}, "attachments":[{"id":"one"}]}});
        for retry in [false, true] {
            let (ready, mut connected) = mpsc::unbounded_channel();
            let config = AdapterConfig {
                name: "signal-fixture".into(),
                factory: Arc::new(Owner(ready)),
                policy: AccessPolicy {
                    users: [format!("aci:{PEER}"), format!("aci:{ACI}")]
                        .into_iter()
                        .collect(),
                    rooms: [("group1".into(), RoomPolicy::default())]
                        .into_iter()
                        .collect(),
                    ..Default::default()
                },
            };
            let gateway = model.gateway(profile.path(), vec![config]).await;
            let ingress = connected.recv().await.unwrap();
            let (mut link, incoming) = Link::intake(device.clone(), local, ingress.clone())
                .await
                .unwrap();
            while !matches!(link.state(), Readiness::Ready { .. }) {
                link.changed().await.unwrap();
            }
            assert_eq!(
                daemon.resumed.lock().unwrap().as_deref(),
                retry.then_some("50-2")
            );
            let instance = if retry { retry_instance } else { 50 };
            let send = |id, envelope: &Value| {
                let data = json!({"account":NUMBER,"envelope":envelope});
                let bytes = format!("id: {instance}-{id}\r\nevent: receive\r\ndata: {data}\r\n\r\n");
                let streams = daemon.streams.lock().unwrap();
                for chunk in bytes.as_bytes().chunks(23) {
                    streams
                        .last()
                        .unwrap()
                        .send(Bytes::copy_from_slice(chunk))
                        .unwrap();
                }
            };
            daemon.say(": keepalive\n\n");
            if !first {
                send(1, &direct);
                send(1, &note); // Same stream ID, distinct logical input.
                daemon.say(
                    "id: 50-2\nevent: receive\ndata: {\"account\":\"+15550100\",\"exception\":{}}\n\n",
                );
            }
            send(3, &group);
            // A malformed next event stops the second run after the group commit.
            daemon.say("id: 50-4\nevent: receive\ndata: [\n\n");
            let mut staged = None;
            let error = incoming
                .run(HashSet::new, async |event| {
                    assert_eq!(event.attachments[0].id, "one");
                    if !retry {
                        return Ok(vec![]);
                    }
                    let manifest = AttachmentManifest {
                        name: "note.txt".into(),
                        size: Some(5),
                        sha256: None,
                    };
                    let grant = ingress
                        .authorize_media(
                            event.media_source(),
                            manifest,
                            MediaPurpose::Attachment,
                            Duration::from_secs(60),
                        )
                        .await?;
                    let file = ingress
                        .stage_attachment(grant, || async { Ok(&b"hello"[..]) })
                        .await?;
                    staged = Some(file.clone());
                    Ok(vec![("one".into(), file)])
                })
                .await
                .unwrap_err();
            if retry {
                assert!(error.to_string().contains("Malformed Signal event"));
            } else {
                assert_eq!(
                    error.downcast_ref(),
                    Some(&mercury_gateway_core::messaging::GatewayError::Invalid)
                );
            }
            if first && retry {
                let status = gateway.messaging_status().await.unwrap();
                assert_eq!(status["connections"][0]["gap"], retry_instance != 50);
            }
            drop(link);
            for (envelope, files) in [
                (&direct, vec![]),
                (&note, vec![]),
                (
                    &group,
                    staged
                        .into_iter()
                        .map(|file| ("one".into(), file))
                        .collect(),
                ),
            ] {
                if (envelope == &group && !retry) || (first && envelope != &group) {
                    continue;
                }
                let event = parse_envelope(local, &HashSet::new(), envelope).unwrap();
                let result = event.submit(&ingress, files, None).await.unwrap();
                assert_eq!(result.receipts[0].disposition, Disposition::Accepted);
                assert!(result.receipts[0].repeated);
            }
            if !first && !retry {
                loop {
                    let requests = model.requests();
                    if let Some(content) = requests.iter().filter_map(|request| {
                        request["messages"].as_array()?.last()?["content"].as_str()
                    }).find(|text| text.contains("hello")) {
                        assert!(content.contains("Quoted message supplied as reference data."));
                        assert!(content.contains(r#""message_id":"98765","text":"earlier reply""#));
                        break;
                    }
                    sleep(Duration::from_millis(10)).await;
                }
                // Invalid quote text must not block the triggering message.
                let mut invalid = direct.clone();
                invalid["timestamp"] = json!(4);
                invalid["dataMessage"]["quote"]["text"] = json!("bad\0quote");
                let event = parse_envelope(local, &HashSet::new(), &invalid).unwrap();
                let result = event.submit(&ingress, vec![], None).await.unwrap();
                assert_eq!(result.receipts[0].disposition, Disposition::Accepted);
                assert!(!result.receipts[0].repeated);
            }
            drop(ingress);
            gateway.shutdown().await.unwrap();
        }
        server.stop().await;
    }
}
