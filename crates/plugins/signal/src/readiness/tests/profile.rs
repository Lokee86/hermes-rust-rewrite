use super::*;
use crate::STOCK_ADAPTER;
use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        StockAdapter,
        test_support::{Model, dispatch},
    },
};

const PEER: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";

fn settings(endpoint: &str) -> Value {
    json!({"endpoint":endpoint,"aci":ACI,"device":2,"access":{"users":[format!("aci:{PEER}")]}})
}

fn create(endpoint: &str, enabled: bool) -> Value {
    json!({"name":"phone", "settings":settings(endpoint), "enabled":enabled})
}

async fn status(owner: &RunningGateway, wanted: impl Fn(&Value) -> bool) -> Value {
    let until = Instant::now() + Duration::from_secs(20);
    loop {
        let snapshot = owner.messaging_status().await.unwrap();
        if wanted(&snapshot) {
            return snapshot;
        }
        assert!(Instant::now() < until, "status {snapshot}");
        sleep(Duration::from_millis(20)).await;
    }
}

async fn ready(owner: &RunningGateway) {
    let snapshot = status(owner, |s| {
        s["connections"][0]["health"] == "ready"
            && s["verification"]["phone"]["signal"]["state"] == "ready"
    })
    .await;
    let check = &snapshot["verification"]["phone"];
    assert_eq!(check["signal"]["state"], "ready");
    assert_eq!(check["signal"]["version"], "0.14.10");
    assert!(check["action"].is_null());
    for hidden in [NUMBER, ACI, PEER, "http://"] {
        assert!(!check.to_string().contains(hidden));
    }
}

async fn stopped(daemon: &Fixture) {
    timeout(Duration::from_secs(10), async {
        while daemon.listening() != 0 {
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("listener survived disable");
}

fn message(daemon: &Fixture, index: u64, sender: &str, message: Value) {
    message_for(daemon, daemon.number(), index, sender, message);
}

fn message_for(daemon: &Fixture, account: &str, index: u64, sender: &str, message: Value) {
    let data = json!({"account":account,"envelope":{
        "sourceUuid":sender, "timestamp":index, "dataMessage":message
    }});
    frame(daemon, index, data);
}

fn frame(daemon: &Fixture, index: u64, data: Value) {
    let frame = format!("id: 50-{index}\nevent: receive\ndata: {data}\n\n");
    daemon
        .streams
        .lock()
        .unwrap()
        .last()
        .unwrap()
        .send(Bytes::from(frame))
        .unwrap();
}

async fn enable(owner: &RunningGateway, enabled: bool) {
    dispatch(
        owner,
        "messaging.profile.enable",
        &json!({"name":"phone","enabled":enabled}),
        true,
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn one_profile_owns_the_listener_until_disabled() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let model = Model::new().await.with_stock_adapter(STOCK_ADAPTER);
    let owner = model.gateway(root.path(), vec![]).await;
    let saved = dispatch(
        &owner,
        "messaging.profile.signal.create",
        &create(&endpoint, false),
        true,
    )
    .await
    .unwrap();
    assert_eq!(saved["enabled"], false);
    for key in ["device", "endpoint", "aci"] {
        assert_eq!(saved["settings"][key], settings(&endpoint)[key]);
    }
    assert_eq!(
        saved["settings"]["access"]["users"],
        settings(&endpoint)["access"]["users"]
    );
    let disabled = owner.messaging_status().await.unwrap();
    assert_eq!(disabled["connections"][0]["health"], "stopped");
    assert!(disabled["verification"].get("phone").is_none());
    assert_eq!(daemon.lists.load(Ordering::SeqCst), 0);
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 0);

    enable(&owner, true).await;
    ready(&owner).await;
    assert_eq!(daemon.targeted.load(Ordering::SeqCst), 1);
    let other_home = root.path().join("profiles").join("other");
    let other = model.gateway(&other_home, vec![]).await;
    dispatch(
        &other,
        "messaging.profile.signal.create",
        &create(&endpoint, true),
        true,
    )
    .await
    .unwrap();
    status(&other, |s| {
        s["connections"][0]["health"] == "account_in_use"
    })
    .await;
    assert_eq!(daemon.listening(), 1);
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 1);

    enable(&owner, false).await;
    ready(&other).await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 2);
    assert_eq!(daemon.listening(), 1);
    let disabled = owner.messaging_status().await.unwrap();
    assert!(disabled["verification"].get("phone").is_none());
    other.shutdown().await.unwrap();
    stopped(&daemon).await;
    owner.shutdown().await.unwrap();
    let lists = daemon.lists.load(Ordering::SeqCst);
    let restored = model.gateway(root.path(), vec![]).await;
    let listed = dispatch(&restored, "messaging.profile.signal.list", &json!({}), true)
        .await
        .unwrap();
    assert_eq!(listed["connections"][0]["enabled"], false);
    assert_eq!(listed["connections"][0]["settings"], saved["settings"]);
    assert_eq!(daemon.lists.load(Ordering::SeqCst), lists);
    restored.shutdown().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn a_repaired_link_reuses_the_saved_device_without_parallel_streams() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let adapter = StockAdapter {
        configure: |_, input| crate::readiness::profile::configure(input, FAST),
        ..STOCK_ADAPTER
    };
    let model = Model::new().await.with_stock_adapter(adapter);
    let owner = model.gateway(root.path(), vec![]).await;
    daemon.unlink();
    *daemon.version.lock().unwrap() = "0.14.9".into();
    dispatch(
        &owner,
        "messaging.profile.signal.create",
        &create(&endpoint, true),
        true,
    )
    .await
    .unwrap();
    let problem = status(&owner, |s| {
        s["verification"]["phone"]["signal"]["state"] == "unsupported_version"
    })
    .await;
    assert!(
        problem["verification"]["phone"]["action"]
            .as_str()
            .unwrap()
            .contains("0.14.10")
    );
    *daemon.version.lock().unwrap() = "0.14.10".into();
    status(&owner, |s| {
        s["verification"]["phone"]["signal"]["state"] == "account_missing"
    })
    .await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 0);
    *daemon.linked.lock().unwrap() = true;
    ready(&owner).await;
    daemon.unlink();
    // Verification changes before the gateway publishes the loss of transport.
    status(&owner, |s| {
        s["verification"]["phone"]["signal"]["state"] == "account_missing"
            && s["connections"][0]["health"] != "ready"
    })
    .await;
    stopped(&daemon).await;
    *daemon.linked.lock().unwrap() = true;
    ready(&owner).await;
    assert_eq!(daemon.listening(), 1);
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 2);
    server.stop().await;
    let outage = status(&owner, |s| {
        s["verification"]["phone"]["signal"]["state"] == "daemon_unavailable"
            && s["connections"][0]["health"] != "ready"
    })
    .await;
    assert!(outage["verification"]["phone"]["action"].is_string());
    let address = endpoint.strip_prefix("http://").unwrap();
    let server = serve(
        daemon.clone(),
        tokio::net::TcpListener::bind(address).await.unwrap(),
    );
    ready(&owner).await;
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 3);
    assert_eq!(daemon.listening(), 1);
    owner.shutdown().await.unwrap();
    stopped(&daemon).await;
    server.stop().await;
}

#[tokio::test]
async fn a_direct_reply_is_confirmed_once_and_restart_recovers_its_cursor() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let model = Model::new().await.with_stock_adapter(STOCK_ADAPTER);
    let owner = model.gateway(root.path(), vec![]).await;
    dispatch(
        &owner,
        "messaging.profile.signal.create",
        &create(&endpoint, true),
        true,
    )
    .await
    .unwrap();
    ready(&owner).await;
    message(
        &daemon,
        1,
        "bbbbbbbb-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        json!({"message":"not selected"}),
    );
    message(
        &daemon,
        2,
        PEER,
        json!({"message":"not direct","groupInfo":{"groupId":"group"}}),
    );
    message(
        &daemon,
        3,
        PEER,
        json!({"message":"media","attachments":[{"id":"item"}]}),
    );
    message(&daemon, 4, PEER, json!({"message":"hello"}));
    status(&owner, |s| s["deliveries"][0]["part_state"] == "sent").await;
    let sent = daemon.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["params"]["account"], ACI);
    assert_eq!(sent[0]["params"]["recipient"], json!([PEER]));
    assert!(
        sent[0]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("hello")
    );
    assert_eq!(sent[0]["params"]["timestamp"], sent[0]["id"]);
    assert_eq!(model.requests().len(), 1);
    owner.shutdown().await.unwrap();
    stopped(&daemon).await;

    let second = model.gateway(root.path(), vec![]).await;
    ready(&second).await;
    assert_eq!(daemon.resumed.lock().unwrap().as_deref(), Some("50-4"));
    *daemon.uncertain.lock().unwrap() = true;
    message(&daemon, 4, PEER, json!({"message":"hello"}));
    message(&daemon, 5, PEER, json!({"message":"again"}));
    let snapshot = status(&second, |s| {
        s["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["part_state"] == "uncertain")
    })
    .await;
    assert_eq!(snapshot["deliveries"].as_array().unwrap().len(), 2);
    assert_eq!(model.requests().len(), 2);
    second.shutdown().await.unwrap();
    stopped(&daemon).await;

    let third = model.gateway(root.path(), vec![]).await;
    ready(&third).await;
    assert_eq!(daemon.resumed.lock().unwrap().as_deref(), Some("50-5"));
    let attempts = daemon.sent.lock().unwrap().clone();
    assert_eq!(attempts.len(), 2);
    assert!(
        attempts[1]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("again")
    );
    assert_ne!(
        attempts[0]["params"]["timestamp"],
        attempts[1]["params"]["timestamp"]
    );
    third.shutdown().await.unwrap();
    server.stop().await;
}

async fn live(daemon: &Fixture, endpoint: &str, root: &std::path::Path) -> (Model, RunningGateway) {
    let model = Model::new().await.with_stock_adapter(STOCK_ADAPTER);
    let owner = model.gateway(root, vec![]).await;
    dispatch(
        &owner,
        "messaging.profile.signal.create",
        &create(endpoint, true),
        true,
    )
    .await
    .unwrap();
    ready(&owner).await;
    assert_eq!(daemon.listening(), 1);
    (model, owner)
}

async fn pause_before_reply(daemon: &Fixture) -> Arc<Notify> {
    let gate = Arc::new(Notify::new());
    *daemon.hold_version.lock().unwrap() = Some(gate.clone());
    // Identify the account by ACI so the gate holds the outbound check.
    message_for(daemon, ACI, 1, PEER, json!({"message":"hello"}));
    timeout(Duration::from_secs(15), daemon.waiting.notified())
        .await
        .unwrap();
    assert!(daemon.sent.lock().unwrap().is_empty());
    gate
}

#[tokio::test]
async fn the_first_message_after_a_number_change_uses_the_same_linked_account() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let (model, owner) = live(&daemon, &endpoint, root.path()).await;
    *daemon.number.lock().unwrap() = Some("+15550200");
    message(&daemon, 1, PEER, json!({"message":"first"}));
    status(&owner, |s| s["deliveries"][0]["part_state"] == "sent").await;
    assert_eq!(model.requests().len(), 1);
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 1);
    let sent = daemon.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["params"]["account"], ACI);
    owner.shutdown().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn a_cached_number_cannot_admit_a_stale_frame_after_relink_on_the_same_stream() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let (model, owner) = live(&daemon, &endpoint, root.path()).await;
    message(&daemon, 1, PEER, json!({"message":"first"}));
    status(&owner, |s| s["deliveries"][0]["part_state"] == "sent").await;
    *daemon.number.lock().unwrap() = Some("+15550200");
    message_for(&daemon, NUMBER, 2, PEER, json!({"message":"stale"}));
    message(&daemon, 3, PEER, json!({"message":"current"}));
    let snapshot = status(&owner, |s| {
        s["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|d| d["part_state"] == "sent")
            .count()
            >= 2
    })
    .await;
    assert_eq!(snapshot["connections"][0]["gap"], true);
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 1);
    assert_eq!(model.requests().len(), 2);
    let sent = daemon.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    assert!(
        sent[1]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("current")
    );
    owner.shutdown().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn a_missing_number_keeps_the_event_until_the_account_can_be_confirmed() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let (model, owner) = live(&daemon, &endpoint, root.path()).await;
    *daemon.number.lock().unwrap() = None;
    let replay = || {
        message_for(
            &daemon,
            NUMBER,
            1,
            PEER,
            json!({"message":"wait for number"}),
        )
    };
    replay();
    let state = status(&owner, |s| {
        daemon.opened.load(Ordering::SeqCst) == 2 || s["connections"][0]["gap"] == true
    })
    .await;
    assert_eq!(state["connections"][0]["gap"], false);
    assert!(model.requests().is_empty());
    ready(&owner).await;
    assert_eq!(daemon.resumed.lock().unwrap().as_deref(), Some("50-0"));
    *daemon.number.lock().unwrap() = Some(NUMBER);
    replay();
    status(&owner, |s| s["deliveries"][0]["part_state"] == "sent").await;
    assert_eq!(model.requests().len(), 1);
    assert_eq!(daemon.sent.lock().unwrap().len(), 1);
    owner.shutdown().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn a_failed_number_lookup_replays_then_skips_a_confirmed_mismatch() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let (model, owner) = live(&daemon, &endpoint, root.path()).await;
    let replay = || {
        message_for(
            &daemon,
            "+15550200",
            1,
            PEER,
            json!({"message":"old account number"}),
        )
    };
    *daemon.fail_list.lock().unwrap() = true;
    replay();
    status(&owner, |_| {
        daemon.opened.load(Ordering::SeqCst) == 2 || !model.requests().is_empty()
    })
    .await;
    assert!(model.requests().is_empty());
    ready(&owner).await;
    assert_eq!(daemon.resumed.lock().unwrap().as_deref(), Some("50-0"));
    replay();
    message(&daemon, 2, PEER, json!({"message":"current number"}));
    let result = status(&owner, |s| s["deliveries"][0]["part_state"] == "sent").await;
    assert_eq!(result["connections"][0]["gap"], true);
    assert_eq!(model.requests().len(), 1);
    assert_eq!(daemon.opened.load(Ordering::SeqCst), 2);
    let sent = daemon.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("current number")
    );
    owner.shutdown().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn an_ambiguous_preflight_reply_cannot_dispatch_a_message() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let (model, owner) = live(&daemon, &endpoint, root.path()).await;
    *daemon.rpc_reply.lock().unwrap() = Some(("version", json!({
        "jsonrpc":"2.0","result":{"version":"0.14.10"},
        "error":{"code":-32603,"message":"private-daemon-detail"}
    })));
    message_for(&daemon, ACI, 1, PEER, json!({"message":"hello"}));
    let snapshot = status(&owner, |s| {
        let row = &s["deliveries"][0];
        row["attempt"].as_u64().is_some_and(|n| n > 0)
            && matches!(row["part_state"].as_str(), Some("pending" | "sent"))
    }).await;
    assert_eq!(snapshot["deliveries"][0]["part_state"], "pending");
    assert!(daemon.sent.lock().unwrap().is_empty());
    assert!(!snapshot.to_string().contains("private-daemon-detail"));
    *daemon.rpc_reply.lock().unwrap() = None;
    status(&owner, |s| s["deliveries"][0]["part_state"] == "sent").await;
    assert_eq!(model.requests().len(), 1);
    assert_eq!(daemon.sent.lock().unwrap().len(), 1);
    owner.shutdown().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn stream_loss_during_preflight_retries_an_unsent_reply() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let (_model, owner) = live(&daemon, &endpoint, root.path()).await;
    let gate = pause_before_reply(&daemon).await;
    *daemon.page.lock().unwrap() = true;
    daemon.streams.lock().unwrap().clear();
    let interrupted = status(&owner, |s| {
        s["verification"]["phone"]["signal"]["state"] == "stream_interrupted"
            && s["connections"][0]["health"] != "ready"
    })
    .await;
    assert_ne!(interrupted["connections"][0]["health"], "ready");
    assert!(interrupted["verification"]["phone"]["action"].is_string());
    gate.notify_one();
    status(&owner, |s| s["deliveries"][0]["part_state"] == "pending").await;
    assert!(daemon.sent.lock().unwrap().is_empty());
    *daemon.page.lock().unwrap() = false;
    ready(&owner).await;
    status(&owner, |s| s["deliveries"][0]["part_state"] == "sent").await;
    assert_eq!(daemon.sent.lock().unwrap().len(), 1);
    owner.shutdown().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn disable_during_preflight_can_recover_only_the_unsent_attempt() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let (_model, owner) = live(&daemon, &endpoint, root.path()).await;
    let gate = pause_before_reply(&daemon).await;
    enable(&owner, false).await;
    stopped(&daemon).await;
    gate.notify_one();
    assert!(daemon.sent.lock().unwrap().is_empty());
    enable(&owner, true).await;
    ready(&owner).await;
    status(&owner, |s| s["deliveries"][0]["part_state"] == "sent").await;
    assert_eq!(daemon.sent.lock().unwrap().len(), 1);
    owner.shutdown().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn disable_after_dispatch_and_sync_echoes_cannot_repeat_a_reply() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let (model, owner) = live(&daemon, &endpoint, root.path()).await;
    let gate = Arc::new(Notify::new());
    *daemon.hold_send.lock().unwrap() = Some(gate.clone());
    message(&daemon, 1, PEER, json!({"message":"first"}));
    timeout(Duration::from_secs(15), daemon.waiting.notified())
        .await
        .unwrap();
    let first = daemon.sent.lock().unwrap()[0]["params"].clone();
    enable(&owner, false).await;
    stopped(&daemon).await;
    gate.notify_one();
    enable(&owner, true).await;
    ready(&owner).await;
    for (index, destination) in [(2, PEER), (3, ACI)] {
        frame(
            &daemon,
            index,
            json!({"account":NUMBER,"envelope":{
                "sourceUuid":ACI,"sourceDevice":2,"syncMessage":{"sentMessage":{
                    "destinationUuid":destination,"timestamp":first["timestamp"],"message":first["message"]
                }}
            }}),
        );
    }
    message(&daemon, 4, ACI, json!({"message":"local echo"}));
    message(&daemon, 5, PEER, json!({"message":"second"}));
    // The first uncertain send holds later replies to this peer until the
    // owner confirms receipt. No echo should have started another turn.
    let snapshot = status(&owner, |s| s["deliveries"].as_array().unwrap().len() >= 2).await;
    let rows = snapshot["deliveries"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(model.requests().len(), 2);
    assert_eq!(daemon.sent.lock().unwrap().len(), 1);
    let prior = rows
        .iter()
        .find(|d| d["part_state"] == "uncertain")
        .unwrap();
    assert!(rows.iter().any(|d| d["state"] == "pending"));
    let resolved = dispatch(
        &owner,
        "messaging.resolve_delivery",
        &json!({
            "connection":prior["connection"], "delivery":prior["id"],
            "part":prior["part"], "attempt":prior["attempt"], "resolution":"delivered"
        }),
        true,
    )
    .await
    .unwrap();
    assert_eq!(resolved["resolved"], true);
    let complete = status(&owner, |s| {
        s["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["part_state"] == "sent")
    })
    .await;
    assert_eq!(complete["deliveries"].as_array().unwrap().len(), 2);
    assert_eq!(model.requests().len(), 2);
    let sent = daemon.sent.lock().unwrap().clone();
    assert_eq!(sent.len(), 2);
    assert!(
        sent[1]["params"]["message"]
            .as_str()
            .unwrap()
            .contains("second")
    );
    owner.shutdown().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn old_direct_route_does_not_notify_a_removed_peer() {
    let (daemon, endpoint, server) = Fixture::start().await;
    let root = tempfile::tempdir().unwrap();
    let (_model, owner) = live(&daemon, &endpoint, root.path()).await;
    message(&daemon, 1, PEER, json!({"message":"hello"}));
    let first = status(&owner, |s| s["deliveries"][0]["part_state"] == "sent").await;
    let route = first["input"][0]["route"].as_str().unwrap();
    let saved = owner.adapter_settings().await.unwrap().remove(0);
    let mut next = settings(&endpoint);
    next["access"]["users"] = json!(["aci:bbbbbbbb-bbbb-4ccc-8ddd-eeeeeeeeeeee"]);
    let change = json!({"name":"phone","revision":saved.revision,"settings":next});
    dispatch(&owner, "messaging.profile.signal.update", &change, true)
        .await
        .unwrap();
    ready(&owner).await;
    owner
        .send_messaging_notification(route, "notice", "should not send".into())
        .unwrap();
    let final_state = status(&owner, |s| {
        s["deliveries"].as_array().unwrap().len() == 2
            && s["deliveries"]
                .as_array()
                .unwrap()
                .iter()
                .all(|r| r["part_state"] == "sent" || r["state"] == "rejected")
    })
    .await;
    assert_eq!(daemon.sent.lock().unwrap().len(), 1, "{final_state}");
    owner.shutdown().await.unwrap();
    server.stop().await;
}

#[tokio::test]
async fn ordinary_chat_needs_no_daemon_even_with_a_saved_disabled_connection() {
    for installed in [false, true] {
        let model = Model::new().await;
        let model = if installed {
            model.with_stock_adapter(STOCK_ADAPTER)
        } else {
            model
        };
        let root = tempfile::tempdir().unwrap();
        let owner = model.gateway(root.path(), vec![]).await;
        if installed {
            let mut params = create("http://127.0.0.1:1", false);
            params.as_object_mut().unwrap().remove("enabled");
            let saved = dispatch(&owner, "messaging.profile.signal.create", &params, true)
                .await
                .unwrap();
            assert_eq!(saved["enabled"], false);
        } else {
            assert!(
                dispatch(&owner, "messaging.profile.signal.list", &json!({}), true)
                    .await
                    .is_err()
            );
        }
        let session = dispatch(&owner, "session.create", &json!({"source":"cli"}), true)
            .await
            .unwrap();
        let id = session["session_id"].as_str().unwrap();
        dispatch(&owner, "session.resume", &json!({"session_id":id}), true)
            .await
            .unwrap();
        dispatch(
            &owner,
            "prompt.submit",
            &json!({
                "session_id":id,"submission_id":"ordinary-chat","text":"hello","queued":true
            }),
            true,
        )
        .await
        .unwrap();
        timeout(Duration::from_secs(15), async {
            while !mercury_gateway_core::messaging::test_support::transcript(&owner, id)
                .await
                .to_string()
                .contains("answer hello")
            {
                sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(model.requests().len(), 1);
        owner.shutdown().await.unwrap();
    }
}

#[test]
fn configuration_requires_a_device_and_explicit_peer_addresses() {
    let base = settings("http://127.0.0.1:8080");
    let config = |input| (STOCK_ADAPTER.configure)(std::path::Path::new("."), input);
    assert!(config(base.clone()).is_ok());
    for (key, value) in [
        ("aci", json!("bad")),
        ("device", json!(0)),
        ("access", json!({})),
        ("access", json!({"users":[NUMBER]})),
        ("access", json!({"users":[format!("aci:{ACI}")]})),
        (
            "access",
            json!({"users":[format!("aci:{PEER}")],"direct_tools":true}),
        ),
        ("endpoint", json!("http://example.com")),
        ("unrecognized", json!(true)),
    ] {
        let mut changed = base.clone();
        changed[key] = value;
        assert!(config(changed).is_err(), "{key}");
    }
}
