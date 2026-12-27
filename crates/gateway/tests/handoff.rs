//! Exercise the bundled plugin over a real native owner connection.
use mercury_engine::{CancellationToken, Config};
use mercury_gateway::{
    Gateway, GatewayConfig, GatewayHost,
    client::{ClientOptions, GatewayClient},
    messaging::{routes::insert_route, storage::Route, *},
};
use serde_json::{Value, json};
use std::{fs, path::Path, sync::Arc, time::Duration};
use tokio::{
    sync::mpsc::{self, UnboundedReceiver, UnboundedSender},
    time::{sleep, timeout},
};

const LIMIT: Duration = Duration::from_secs(12);

#[derive(Clone)]
struct Channel {
    ready: UnboundedSender<Ingress>,
    sent: UnboundedSender<SendAttempt>,
}

impl AdapterFactory for Channel {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: "fixture".into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities {
                threads: true,
                ..Capabilities::TEXT
            },
        }
    }

    fn connect(
        &self,
        _: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(async {
            Ok(VerifiedAdapter {
                account: "alice".into(),
                adapter: Arc::new(self.clone()),
            })
        })
    }
}

impl Adapter for Channel {
    fn listen(
        &self,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, ConnectionFailure> {
        Box::pin(async move {
            self.ready.send(ingress).unwrap();
            cancel.cancelled().await;
            ConnectionFailure::Stopped
        })
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        Ok(vec![DeliveryPart {
            room: intent.room.clone(),
            body: intent.body.clone(),
            effect: Effect::default(),
            edit_target: None,
        }])
    }

    fn send(
        &self,
        attempt: SendAttempt,
        _: Ingress,
        _: CancellationToken,
    ) -> AdapterFuture<'_, DeliveryResult> {
        Box::pin(async move {
            let DeliveryBody::Reply(message) = &attempt.payload.body else {
                panic!("expected text")
            };
            let result = match message.text.as_str() {
                "reject" => DeliveryResult::Rejected,
                "unknown" => DeliveryResult::Uncertain,
                _ => DeliveryResult::Confirmed {
                    receipt: attempt.delivery_id.clone(),
                    editable_message: None,
                },
            };
            self.sent.send(attempt).unwrap();
            result
        })
    }
}

fn config(root: &Path) -> GatewayConfig {
    GatewayConfig::new(
        root,
        Config {
            model: "fixture".into(),
            api_key: "fixture".into(),
            base_url: "http://127.0.0.1:1/v1".into(),
            ..Default::default()
        },
    )
}

async fn owner(config: GatewayConfig) -> (GatewayHost, GatewayClient) {
    let host = GatewayHost::bind(([127, 0, 0, 1], 0).into()).await.unwrap();
    let socket = host.start_profile(config).await.unwrap();
    let client = GatewayClient::new(ClientOptions::default());
    socket.connect(&client).await.unwrap();
    (host, client)
}

async fn start(
    root: &Path,
) -> (
    GatewayHost,
    GatewayClient,
    Ingress,
    UnboundedReceiver<SendAttempt>,
) {
    let (ready, mut connected) = mpsc::unbounded_channel();
    let (sent, attempts) = mpsc::unbounded_channel();
    let mut config = config(root);
    config.adapters.push(AdapterConfig {
        name: "fixture".into(),
        factory: Arc::new(Channel { ready, sent }),
        policy: AccessPolicy {
            users: ["alice".to_owned()].into(),
            ..Default::default()
        },
    });
    let (host, client) = owner(config).await;
    let ingress = timeout(LIMIT, connected.recv()).await.unwrap().unwrap();
    (host, client, ingress, attempts)
}

fn route(ingress: &Ingress, thread: &str) -> Route {
    let room = Room {
        kind: RoomKind::Direct,
        chat: "alice".into(),
        thread: Some(thread.into()),
    };
    let route = Route::new(ingress.connection_name(), room, None).unwrap();
    ingress
        .storage()
        .write(|tx| insert_route(tx, &route))
        .unwrap();
    route
}

async fn receipt(client: &GatewayClient, id: &Value, state: &str) -> Value {
    timeout(LIMIT, async {
        loop {
            let status = client.request("messaging.status", json!({})).await.unwrap();
            if let Some(row) = status["deliveries"]
                .as_array()
                .unwrap()
                .iter()
                .find(|d| d["id"] == *id && (d["state"] == state || d["part_state"] == state))
            {
                return row.clone();
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("owner receipt")
}

fn enable(root: &Path) {
    let home = root.join("plugin-data/handoff");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("enabled"), []).unwrap();
}

async fn visible(client: &GatewayClient, expected: bool) {
    let discovery = client.request("rpc.discover", json!({})).await.unwrap();
    let methods = discovery["methods"].as_array().unwrap();
    for name in ["handoff.request", "handoff.state", "handoff.fail"] {
        assert_eq!(methods.iter().any(|v| v == name), expected);
    }
}

#[tokio::test]
async fn manual_delivery_works_without_the_plugin_and_web_clients_cannot_opt_in() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (host, client, ingress, mut sent) = start(root).await;
    let dest = route(&ingress, "manual");
    visible(&client, false).await;
    let request = json!({"request_id":"one","route":dest.id,"text":"ordinary"});
    assert!(
        client
            .request("handoff.request", request.clone())
            .await
            .is_err()
    );
    let delivery = client
        .request("messaging.send", request.clone())
        .await
        .unwrap();
    receipt(&client, &delivery["delivery_id"], "sent").await;
    assert_eq!(sent.try_recv().unwrap().payload.room, dest.room);
    enable(root);
    visible(&client, cfg!(feature = "handoff")).await;
    let tables: i64 = ingress
        .storage()
        .read(|db| {
            Ok(db.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='handoff_queue'",
                [],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    assert_eq!(tables, 0);
    client.close();
    drop(ingress);
    host.shutdown().await.unwrap();

    let gateway = Gateway::start(config(root)).await.unwrap();
    let web = GatewayClient::new(ClientOptions::default());
    web.connect_native(&gateway.http_url(), gateway.token())
        .await
        .unwrap();
    visible(&web, false).await;
    assert!(web.request("handoff.request", request).await.is_err());
    web.close();
    gateway.shutdown().await.unwrap();
}

#[cfg(feature = "handoff")]
#[tokio::test]
async fn late_failure_reads_the_exact_receipt_after_restart_outside_the_status_window() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    enable(root);
    let (host, client, ingress, mut sent) = start(root).await;
    visible(&client, true).await;
    let dest = route(&ingress, "first");
    let other = route(&ingress, "second");
    let request = json!({"request_id":"one","route":dest.id,"text":"handoff"});
    let first = client
        .request("handoff.request", request.clone())
        .await
        .unwrap();
    let delivered = &first["delivery_id"];
    assert_eq!(first["state"], "pending");
    receipt(&client, delivered, "sent").await;
    let actual = sent.try_recv().unwrap();
    assert_eq!(actual.delivery_id, *delivered);
    assert_eq!(actual.payload.room, dest.room);
    assert!(sent.try_recv().is_err());
    for invalid in [
        json!({"request_id":"one","route":dest.id,"text":"changed"}),
        json!({"request_id":"one","route":other.id,"text":"handoff"}),
        json!({"request_id":"two","route":other.id,"text":"second","session_id":"private"}),
        json!({"request_id":"two","route":other.id,"text":"second","profile_id":"wrong"}),
    ] {
        assert!(client.request("handoff.request", invalid).await.is_err());
    }
    // Evict the successful receipt from the dashboard without consuming it through the plugin.
    ingress
        .storage()
        .write(|tx| {
            let offline = Route::new("other-account", other.room.clone(), None)?;
            insert_route(tx, &offline)?;
            let part = DeliveryPart {
                room: offline.room.clone(),
                body: DeliveryBody::Reply(Message::text("other")),
                effect: Effect::default(),
                edit_target: None,
            };
            for n in 0..201 {
                let id = storage::queue_notification(
                    tx,
                    &offline.id,
                    &format!("unrelated-{n}"),
                    "other".into(),
                )?;
                assert!(storage::install_plan(
                    tx,
                    &offline.connection,
                    &id,
                    std::slice::from_ref(&part)
                )?);
            }
            Ok(())
        })
        .unwrap();
    client.close();
    drop(ingress);
    host.shutdown().await.unwrap();

    let (host, client, _, mut sent) = start(root).await;
    let status = client.request("messaging.status", json!({})).await.unwrap();
    assert_eq!(status["deliveries"].as_array().unwrap().len(), 200);
    assert!(
        status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .all(|d| d["id"] != *delivered)
    );
    let failed = client
        .request(
            "handoff.request",
            json!({"request_id":"two","route":other.id,"text":"reject"}),
        )
        .await
        .unwrap();
    receipt(&client, &failed["delivery_id"], "rejected").await;
    let report =
        |request: &str, delivery: &Value| json!({"request_id":request,"delivery_id":delivery});
    assert!(
        client
            .request("handoff.fail", report("one", &failed["delivery_id"]))
            .await
            .is_err()
    );
    let late = client
        .request("handoff.fail", report("one", delivered))
        .await
        .unwrap();
    assert_eq!(late["state"], "delivered");
    assert_eq!(late["applied"], false);
    assert_eq!(
        client.request("handoff.request", request).await.unwrap()["state"],
        "delivered"
    );
    for applied in [true, false] {
        let failure = client
            .request("handoff.fail", report("two", &failed["delivery_id"]))
            .await
            .unwrap();
        assert_eq!(failure["state"], "failed");
        assert_eq!(failure["applied"], applied);
    }
    let page = client
        .request("handoff.state", json!({"route":dest.id}))
        .await
        .unwrap();
    assert_eq!(page["items"].as_array().unwrap().len(), 1);
    assert_eq!(page["items"][0]["state"], "delivered");
    assert_eq!(sent.try_recv().unwrap().delivery_id, failed["delivery_id"]);
    assert!(sent.try_recv().is_err());
    client.close();
    host.shutdown().await.unwrap();
}

#[cfg(feature = "handoff")]
#[tokio::test]
async fn disabling_the_queue_leaves_recovery_and_uncertain_resolution_with_the_owner() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    enable(root);
    let (host, client, ingress, _) = start(root).await;
    let dest = route(&ingress, "offline");
    drop(ingress);
    client.close();
    host.shutdown().await.unwrap();

    let (host, client) = owner(config(root)).await;
    let request = json!({"route":dest.id,"request_id":"one","text":"unknown"});
    let (a, b) = tokio::join!(
        client.request("handoff.request", request.clone()),
        client.request("handoff.request", request.clone())
    );
    let queued = a.unwrap();
    assert_eq!(queued, b.unwrap());
    let delivery = &queued["delivery_id"];
    assert_eq!(queued["state"], "pending");
    let fail = json!({"request_id":"one","delivery_id":delivery});
    let early = client.request("handoff.fail", fail.clone()).await.unwrap();
    assert_eq!(early["state"], "pending");
    assert_eq!(early["applied"], false);
    let db = mercury_engine::db::open(root).unwrap();
    db.execute(
        "UPDATE messaging_routes SET blocked=1 WHERE id=?1",
        [&dest.id],
    )
    .unwrap();
    let held = client.request("handoff.request", request).await.unwrap();
    assert_eq!(held["state"], "blocked");
    assert_eq!(held["delivery_id"], *delivery);
    db.execute(
        "UPDATE messaging_routes SET blocked=0 WHERE id=?1",
        [&dest.id],
    )
    .unwrap();
    drop(db);
    fs::remove_file(root.join("plugin-data/handoff/enabled")).unwrap();
    visible(&client, false).await;
    assert!(client.request("handoff.fail", fail.clone()).await.is_err());
    client.close();
    host.shutdown().await.unwrap();

    let (host, client, _, mut sent) = start(root).await;
    visible(&client, false).await;
    let row = receipt(&client, delivery, "uncertain").await;
    assert_eq!(sent.try_recv().unwrap().delivery_id, *delivery);
    enable(root);
    let late = client.request("handoff.fail", fail).await.unwrap();
    assert_eq!(late["state"], "uncertain");
    assert_eq!(late["applied"], false);
    let resolved = client
        .request(
            "messaging.resolve_delivery",
            json!({
                "connection":row["connection"],"delivery":delivery,
                "part":row["part"],"attempt":row["attempt"],"resolution":"delivered",
            }),
        )
        .await
        .unwrap();
    assert_eq!(resolved["resolved"], true);
    let settled = client
        .request("handoff.state", json!({"request_id":"one"}))
        .await
        .unwrap();
    assert_eq!(settled["state"], "delivered");
    assert!(sent.try_recv().is_err());
    client.close();
    host.shutdown().await.unwrap();
}

#[cfg(feature = "handoff")]
#[tokio::test]
async fn queue_reports_terminal_receipts_without_promoting_submission_to_success() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    enable(root);
    let (host, client) = owner(config(root)).await;
    let mut db = mercury_engine::db::open(root).unwrap();
    let route = Route::new(
        "offline",
        Room {
            kind: RoomKind::Direct,
            chat: "alice".into(),
            thread: None,
        },
        None,
    )
    .unwrap();
    let tx = db.transaction().unwrap();
    insert_route(&tx, &route).unwrap();
    tx.commit().unwrap();
    // Adapter conformance exercises how the owner creates these receipts.
    // Seed their committed outcomes to isolate queue reconciliation.
    for (receipt, expected) in [
        ("submitted", "submitted"),
        ("partial", "partial"),
        ("discarded", "failed"),
    ] {
        let request = json!({"request_id":receipt,"route":route.id,"text":"message"});
        let item = client.request("handoff.request", request).await.unwrap();
        let delivery = item["delivery_id"].as_str().unwrap();
        assert_eq!(
            db.execute(
                "UPDATE messaging_deliveries SET stage=?1 WHERE id=?2 AND stage='pending'",
                [receipt, delivery]
            )
            .unwrap(),
            1
        );
        let report = json!({"request_id":receipt,"delivery_id":delivery});
        let result = client.request("handoff.fail", report).await.unwrap();
        assert_eq!(result["state"], expected);
        assert_eq!(result["applied"], receipt == "discarded");
    }
    let page = client
        .request("handoff.state", json!({"route":route.id}))
        .await
        .unwrap();
    let states: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["state"].as_str().unwrap())
        .collect();
    assert_eq!(states, ["submitted", "partial", "failed"]);
    client.close();
    host.shutdown().await.unwrap();
}

#[cfg(feature = "handoff")]
fn queued_rows(db: &rusqlite::Connection) -> (i64, i64) {
    db.query_row(
        "SELECT (SELECT count(*) FROM messaging_deliveries), (SELECT count(*) FROM handoff_queue)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

#[cfg(feature = "handoff")]
#[tokio::test]
async fn failed_queue_insert_rolls_back_the_outbox_and_never_crosses_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    enable(root);
    let (host, client, ingress, mut sent) = start(root).await;
    let dest = route(&ingress, "atomic");
    let list = json!({"route":dest.id});
    assert_eq!(
        client.request("handoff.state", list.clone()).await.unwrap()["items"],
        json!([])
    );
    let request = json!({"request_id":"one","route":dest.id,"text":"send once"});
    let db = mercury_engine::db::open(root).unwrap();
    db.execute_batch(
        "CREATE TRIGGER refuse_handoff BEFORE INSERT ON handoff_queue
        BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
    )
    .unwrap();
    let failure = client
        .request("handoff.request", request.clone())
        .await
        .unwrap_err();
    assert_eq!(failure.reason(), Some("internal_error"));
    assert!(!failure.to_string().contains("fixture"));
    assert_eq!(queued_rows(&db), (0, 0));
    db.execute_batch("DROP TRIGGER refuse_handoff;").unwrap();
    db.execute(
        "UPDATE messaging_routes SET blocked=1 WHERE id=?1",
        [&dest.id],
    )
    .unwrap();
    assert!(
        client
            .request("handoff.request", request.clone())
            .await
            .is_err()
    );
    assert_eq!(queued_rows(&db), (0, 0));
    db.execute(
        "UPDATE messaging_routes SET blocked=0 WHERE id=?1",
        [&dest.id],
    )
    .unwrap();
    let queued = client
        .request("handoff.request", request.clone())
        .await
        .unwrap();
    receipt(&client, &queued["delivery_id"], "sent").await;
    db.execute(
        "UPDATE messaging_routes SET blocked=1 WHERE id=?1",
        [&dest.id],
    )
    .unwrap();
    let replay = client
        .request("handoff.request", request.clone())
        .await
        .unwrap();
    assert_eq!(replay["state"], "delivered");
    assert_eq!(replay["delivery_id"], queued["delivery_id"]);
    assert_eq!(replay["position"], queued["position"]);
    assert!(
        client
            .request(
                "handoff.request",
                json!({"request_id":"one","route":dest.id,"text":"changed"})
            )
            .await
            .is_err()
    );
    assert_eq!(queued_rows(&db), (1, 1));
    assert_eq!(sent.try_recv().unwrap().delivery_id, queued["delivery_id"]);
    assert!(sent.try_recv().is_err());
    let page = client
        .request(
            "handoff.state",
            json!({"route":dest.id,"after":queued["position"]}),
        )
        .await
        .unwrap();
    assert_eq!(page["items"], json!([]));
    let other = tempfile::tempdir().unwrap();
    enable(other.path());
    let (second, peer) = owner(config(other.path())).await;
    assert!(
        peer.request("handoff.state", json!({"request_id":"one"}))
            .await
            .is_err()
    );
    assert!(peer.request("handoff.request", request).await.is_err());
    assert_eq!(
        peer.request("handoff.state", list).await.unwrap()["items"],
        json!([])
    );
    peer.close();
    second.shutdown().await.unwrap();
    client.close();
    host.shutdown().await.unwrap();
}
