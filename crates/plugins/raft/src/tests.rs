use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        EnrollmentCredential, WakeTarget,
        test_support::{Model, dispatch},
    },
};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

const TOKEN: &str = "fixture-bridge-token";

#[test]
fn configure_uses_the_documented_defaults_and_validates_bounds() {
    let root = tempfile::tempdir().unwrap();
    let stock = crate::configure(root.path(), json!({})).unwrap();
    assert_eq!(stock.settings["wake_port"], 8769);
    assert_eq!(stock.settings["activity_limit"], 32);
    for limit in [0usize, 129] {
        assert!(
            crate::configure(root.path(), json!({"activity_limit": limit})).is_err(),
            "activity_limit {limit} is out of range"
        );
    }
    assert!(crate::configure(root.path(), json!({"activity_limit": 128})).is_ok());
}

#[test]
fn replace_credential_only_notices_bridge_settings() {
    let same = json!({"wake_port": 1, "activity_limit": 8});
    assert!(!crate::replace_credential(&same, &same));
    assert!(!crate::replace_credential(
        &same,
        &json!({"wake_port": 1, "activity_limit": 8, "other": 9})
    ));
    assert!(crate::replace_credential(
        &same,
        &json!({"wake_port": 2, "activity_limit": 8})
    ));
    assert!(crate::replace_credential(
        &same,
        &json!({"wake_port": 1, "activity_limit": 9})
    ));
}

#[test]
fn descriptor_advertises_wake_without_text_delivery() {
    let root = tempfile::tempdir().unwrap();
    let stock = crate::configure(root.path(), json!({})).unwrap();
    let descriptor = stock.factory.descriptor();
    assert_eq!(descriptor.platform, "raft");
    assert!(descriptor.capabilities.wake);
    assert_eq!(descriptor.capabilities.prompt_text.limit, 0);
    assert!(!descriptor.capabilities.prompt_text.escaped);
}

#[tokio::test]
async fn connect_enrolled_validates_the_bridge_token() {
    use mercury_gateway_core::messaging::{
        DeliveryBody, DeliveryIntent, Message, Room, RoomKind,
    };
    let root = tempfile::tempdir().unwrap();
    let stock = crate::configure(root.path(), json!({"wake_port": 0, "activity_limit": 16}))
        .unwrap();
    let factory = stock.factory.clone();
    assert!(factory
        .connect(CancellationToken::new())
        .await
        .is_err());
    for secret in ["x".repeat(513), "a\u{1}b".to_owned()] {
        let credential = EnrollmentCredential::new(secret).unwrap();
        assert!(
            factory
                .connect_enrolled(credential, CancellationToken::new())
                .await
                .is_err()
        );
    }
    let credential = EnrollmentCredential::new("x".repeat(512)).unwrap();
    let verified = factory
        .connect_enrolled(credential, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(verified.account, "raft");
    assert!(!verified.adapter.initial_transport_ready());
    let installation = verified.adapter.verified_installation().unwrap();
    assert_eq!(installation.receiver.as_deref(), Some("raft:wake"));
    let intent = DeliveryIntent {
        id: "d".into(),
        room: Room {
            kind: RoomKind::Direct,
            chat: "c".into(),
            thread: None,
        },
        reply_anchor: None,
        edit_target: None,
        body: DeliveryBody::Reply(Message::text("hi")),
    };
    assert!(verified.adapter.prepare(&intent).is_err());
    let status = factory.verification_status().unwrap();
    assert_eq!(status["wake_port"], 0);
    assert_eq!(status["wake_path"], "/raft/wake");
    assert_eq!(status["ready"], false);
    assert_eq!(status["wakes"], 0);
}

#[test]
fn wake_id_accepts_the_documented_shape_only() {
    use crate::intake::{WakeRequest, wake_id};
    let check = |value: Value| {
        serde_json::from_value::<WakeRequest>(value)
            .ok()
            .and_then(|request| wake_id(&request))
    };
    assert_eq!(
        check(json!({"id": "w1", "time": "t", "attempt": 2})).as_deref(),
        Some("w1")
    );
    let id = "x".repeat(512);
    assert_eq!(check(json!({"id": id})).as_deref(), Some(id.as_str()));
    for value in [
        json!({"id": ""}),
        json!({"id": "   "}),
        json!({"id": "x".repeat(513)}),
        json!({"id": "a\nb"}),
        json!({"id": 7}),
        json!({"time": 1}),
        json!({"id": "w", "extra": 1}),
        json!({"id": "w", "time": {}}),
        json!({"id": "w", "attempt": true}),
    ] {
        assert_eq!(check(value.clone()), None, "{value}");
    }
}

#[test]
fn constant_time_eq_compares_every_byte() {
    use crate::intake::constant_time_eq;
    assert!(constant_time_eq(b"token", b"token"));
    assert!(!constant_time_eq(b"token", b"toker"));
    assert!(!constant_time_eq(b"token", b"tok"));
    assert!(!constant_time_eq(b"", b"x"));
}

#[test]
fn wake_status_maps_each_disposition_to_http() {
    use axum::http::StatusCode;
    use mercury_gateway_core::messaging::Disposition;
    for (disposition, code) in [
        (Disposition::Accepted, StatusCode::ACCEPTED),
        (Disposition::Coalesced, StatusCode::ACCEPTED),
        (Disposition::Deferred, StatusCode::ACCEPTED),
        (Disposition::Conflict, StatusCode::CONFLICT),
        (Disposition::Forbidden, StatusCode::FORBIDDEN),
        (Disposition::Invalid, StatusCode::BAD_REQUEST),
        (Disposition::Unsupported, StatusCode::BAD_REQUEST),
        (Disposition::Muted, StatusCode::SERVICE_UNAVAILABLE),
    ] {
        assert_eq!(crate::intake::wake_status(disposition), code);
    }
    assert_eq!(
        crate::intake::unavailable().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(crate::intake::MAX_BODY, 16 * 1024);
}

fn model() -> impl std::future::Future<Output = Model> {
    async { Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER) }
}

async fn configure_and_enroll(gateway: &RunningGateway, name: &str) -> Value {
    dispatch(
        gateway,
        "messaging.profile.raft.create",
        &json!({"name": name, "settings": {"wake_port": 0, "activity_limit": 16}}),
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
    .expect("Raft gateway status condition")
}

async fn post(
    client: &reqwest::Client,
    port: u16,
    path: &str,
    token: &str,
    body: Value,
) -> reqwest::Result<reqwest::Response> {
    client
        .post(format!("http://127.0.0.1:{port}{path}"))
        .bearer_auth(token)
        .json(&body)
        .send()
        .await
}

async fn wake_target(gateway: &RunningGateway, name: &str) {
    gateway
        .set_messaging_wake_target(
            name,
            WakeTarget {
                target: "session-raft".into(),
                instructions: "Check Raft inbox and reply.".into(),
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn raft_wake_activity_drain_restart_and_revocation() {
    let root = tempfile::tempdir().unwrap();
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let status = configure_and_enroll(&gateway, "raft-one").await;
    let port = status["verification"]["raft-one"]["wake_port"]
        .as_u64()
        .unwrap() as u16;
    wake_target(&gateway, "raft-one").await;
    let client = reqwest::Client::new();

    let response = post(
        &client,
        port,
        "/raft/wake",
        TOKEN,
        json!({"id": "wake-1", "time": "2026-12-29T00:00:00Z", "attempt": 1}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 202);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["id"], "wake-1");
    assert_eq!(body["disposition"], "accepted");
    wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "wake-1" && row["state"] == "done")
        })
    })
    .await;
    assert_eq!(model.requests().len(), 1);
    let status = gateway.messaging_status().await.unwrap();
    assert_eq!(status["verification"]["raft-one"]["wakes"], 1);

    let response = post(
        &client,
        port,
        "/raft/activity/drain",
        TOKEN,
        json!({"limit": 16}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    let drain: Value = response.json().await.unwrap();
    let events = drain["events"].as_array().unwrap();
    assert!(!events.is_empty());
    assert!(events.iter().any(|event| event["status"] == "complete"));
    assert_eq!(drain["dropped"], 0);
    let status = gateway.messaging_status().await.unwrap();
    assert_eq!(status["verification"]["raft-one"]["activity_drains"], 1);

    let response = post(
        &client,
        port,
        "/raft/wake",
        TOKEN,
        json!({"id": "wake-1", "time": "2026-12-29T00:00:00Z", "attempt": 2}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 202);
    let body: Value = response.json().await.unwrap();
    assert_eq!(body["repeated"], true);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(model.requests().len(), 1);
    let status = gateway.messaging_status().await.unwrap();
    assert_eq!(status["verification"]["raft-one"]["wakes"], 2);

    let response = post(
        &client,
        port,
        "/raft/wake",
        "wrong-token",
        json!({"id": "wake-2"}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 401);

    let response = post(
        &client,
        port,
        "/raft/wake",
        TOKEN,
        json!({"id": "wake-2", "text": "private message"}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 400);

    let response = post(&client, port, "/raft/wake", TOKEN, json!({"time": 1}))
        .await
        .unwrap();
    assert_eq!(response.status(), 400);

    let response = post(
        &client,
        port,
        "/raft/activity/drain",
        TOKEN,
        json!({"limit": 0}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 400);

    gateway.shutdown().await.unwrap();
    let resumed = model.gateway(root.path(), vec![]).await;
    let status = wait_status(&resumed, |status| {
        status["verification"]["raft-one"]["ready"] == true
    })
    .await;
    let port = status["verification"]["raft-one"]["wake_port"]
        .as_u64()
        .unwrap() as u16;
    wake_target(&resumed, "raft-one").await;
    let response = post(&client, port, "/raft/wake", TOKEN, json!({"id": "wake-1"}))
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(model.requests().len(), 1);

    let response = post(&client, port, "/raft/wake", TOKEN, json!({"id": "wake-3"}))
        .await
        .unwrap();
    assert_eq!(response.status(), 202);
    wait_status(&resumed, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "wake-3" && row["state"] == "done")
        })
    })
    .await;
    assert_eq!(model.requests().len(), 2);

    resumed.enable_adapter("raft-one", false).await.unwrap();
    let stopped = post(&client, port, "/raft/wake", TOKEN, json!({"id": "wake-4"})).await;
    assert!(stopped.is_err() || stopped.unwrap().status() != 202);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(model.requests().len(), 2);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn raft_bridge_bounds_and_auth_edge_cases() {
    let root = tempfile::tempdir().unwrap();
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let status = configure_and_enroll(&gateway, "raft-two").await;
    let port = status["verification"]["raft-two"]["wake_port"]
        .as_u64()
        .unwrap() as u16;
    wake_target(&gateway, "raft-two").await;
    let client = reqwest::Client::new();

    // A same-length wrong token still fails the byte-for-byte comparison.
    let response = post(
        &client,
        port,
        "/raft/wake",
        "fixture-bridge-tokan",
        json!({"id": "w"}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 401);
    let status = gateway.messaging_status().await.unwrap();
    assert_eq!(status["verification"]["raft-two"]["auth_failures"], 1);

    // The body bound admits exactly MAX_BODY and refuses one byte past it.
    let pad = "t".repeat(16 * 1024 - json!({"id": "wake-big", "time": ""}).to_string().len());
    let response = post(
        &client,
        port,
        "/raft/wake",
        TOKEN,
        json!({"id": "wake-big", "time": pad}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 202);
    let pad = "t".repeat(16 * 1024 - json!({"limit": 16, "pad": ""}).to_string().len());
    let response = post(
        &client,
        port,
        "/raft/activity/drain",
        TOKEN,
        json!({"limit": 16, "pad": pad}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 200);
    let response = post(
        &client,
        port,
        "/raft/wake",
        TOKEN,
        json!({"id": "w", "time": "x".repeat(16 * 1024)}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 413);

    // Wake ids ride to the gateway: 512 bytes pass, 513 are refused locally.
    let response = post(
        &client,
        port,
        "/raft/wake",
        TOKEN,
        json!({"id": "x".repeat(512)}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 202);
    let response = post(
        &client,
        port,
        "/raft/wake",
        TOKEN,
        json!({"id": "x".repeat(513)}),
    )
    .await
    .unwrap();
    assert_eq!(response.status(), 400);

    gateway.shutdown().await.unwrap();
}
