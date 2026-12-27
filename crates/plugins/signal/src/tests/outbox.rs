//! Exercise the real recipient ledger with Signal replies. Use a loopback model and no live device.
use super::*;
use crate::intake::{LinkedDevice, parse_envelope};
use mercury_engine::CancellationToken;
use mercury_gateway_core::{
    RunningGateway,
    messaging::{
        AccessPolicy, Adapter, AdapterConfig, AdapterFactory, AdapterFuture, Advance,
        CONTRACT_VERSION, Capabilities, ConnectionFailure, DeliveryIntent, Descriptor, Disposition,
        EffectIdentity, EffectObservation, Ingress, ObservationResult, PreparationFailure,
        ProviderDeliveryState, RoomPolicy, VerifiedAdapter,
        test_support::{Model, account_retry_at_ms},
    },
};
use std::{collections::HashSet, sync::Arc, time::Instant};
use tokio::{sync::mpsc, time::timeout};

const BACKOFF: Duration = Duration::from_secs(8);

fn now_ms() -> i64 {
    std::time::UNIX_EPOCH.elapsed().unwrap().as_millis() as i64
}

#[derive(Clone)]
struct Group {
    ready: mpsc::UnboundedSender<Ingress>,
    sent: mpsc::UnboundedSender<(i64, SendAttempt)>,
    first: Value,
}

impl AdapterFactory for Group {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: "signal-fixture".into(),
            version: CONTRACT_VERSION,
            capabilities: Capabilities::TEXT,
        }
    }

    fn connect(
        &self,
        _: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(async {
            Ok(VerifiedAdapter {
                account: "linked".into(),
                adapter: Arc::new(self.clone()),
            })
        })
    }
}

impl Adapter for Group {
    fn listen(
        &self,
        ingress: Ingress,
        stop: CancellationToken,
    ) -> AdapterFuture<'_, ConnectionFailure> {
        Box::pin(async move {
            self.ready.send(ingress).unwrap();
            stop.cancelled().await;
            ConnectionFailure::Stopped
        })
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        Ok(vec![DeliveryPart {
            room: intent.room.clone(),
            body: intent.body.clone(),
            effect: Effect {
                recipients: members(),
                ..Default::default()
            },
            edit_target: None,
        }])
    }

    fn send(
        &self,
        attempt: SendAttempt,
        _: Ingress,
        _: CancellationToken,
    ) -> AdapterFuture<'_, DeliveryResult> {
        let result = if attempt.attempt == 1 {
            group_send_result(&attempt, 7, TIME, &self.first)
        } else {
            let mut next = reply(json!([row(A, "SUCCESS"), row(B, "SUCCESS")]), false);
            next["id"] = json!(8);
            next["result"]["timestamp"] = json!(TIME + 1);
            group_send_result(&attempt, 8, TIME + 1, &next)
        };
        self.sent.send((now_ms(), attempt)).unwrap();
        Box::pin(async move { result })
    }
}

async fn part(owner: &RunningGateway, stage: &str) -> Value {
    let until = Instant::now() + Duration::from_secs(15);
    loop {
        let status = owner.messaging_status().await.unwrap();
        let [item] = status["deliveries"].as_array().unwrap().as_slice() else {
            panic!("expected one delivery part: {status}");
        };
        if item["part_state"] == stage {
            return item.clone();
        }
        assert!(Instant::now() < until, "expected {stage}: {status}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

async fn open(
    model: &Model,
    profile: &std::path::Path,
    sent: &mpsc::UnboundedSender<(i64, SendAttempt)>,
    rows: &Value,
) -> (RunningGateway, Ingress) {
    let (ready, mut connected) = mpsc::unbounded_channel();
    let config = AdapterConfig {
        name: "signal-fixture".into(),
        factory: Arc::new(Group {
            ready,
            sent: sent.clone(),
            first: reply(rows.clone(), true),
        }),
        policy: AccessPolicy {
            users: members(),
            rooms: [(GROUP.into(), RoomPolicy::default())]
                .into_iter()
                .collect(),
            ..Default::default()
        },
    };
    let owner = model.gateway(profile, vec![config]).await;
    let ingress = timeout(Duration::from_secs(10), connected.recv())
        .await
        .unwrap()
        .unwrap();
    (owner, ingress)
}

// Both members use the same sent timestamp. Only the missing member can settle the part.
async fn late_receipts(owner: &RunningGateway, ingress: &Ingress, attempt: &SendAttempt) {
    let pending = ingress.uncertain_deliveries().await.unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].delivery_id, attempt.delivery_id);
    let mut statuses = Vec::new();
    for (recipient, stage) in [(A, "uncertain"), (B, "sent")] {
        let observed_at_ms = now_ms();
        let observation = EffectObservation {
            event: format!("delivered-{recipient}"),
            room: attempt.payload.room.clone(),
            identity: EffectIdentity::ProviderId(TIME.to_string()),
            recipient: Some(format!("aci:{recipient}")),
            observed_at_ms,
            state: ProviderDeliveryState::Delivered,
            receipt: None,
        };
        assert_eq!(
            ingress.observe_delivery(observation.clone()).await.unwrap(),
            ObservationResult::Applied
        );
        assert_eq!(
            ingress.observe_delivery(observation).await.unwrap(),
            ObservationResult::Repeated
        );
        statuses.push(json!({
            "recipient": format!("aci:{recipient}"), "state": "delivered", "observed_at_ms": observed_at_ms
        }));
        let current = part(owner, stage).await;
        assert_eq!(current["id"], attempt.delivery_id);
        assert_eq!(current["attempt"], 1);
        assert_eq!(current["provider_status"], json!(statuses));
        assert_eq!(
            current["recipients"][format!("aci:{A}")]["accepted"]["receipt"],
            TIME.to_string()
        );
        let other = &current["recipients"][format!("aci:{B}")];
        if recipient == A {
            assert_eq!(other, "uncertain");
            assert_eq!(ingress.uncertain_deliveries().await.unwrap(), pending);
        } else {
            assert_eq!(other["accepted"]["receipt"], TIME.to_string());
        }
    }
}

async fn restart(
    rows: Value,
    initial: &str,
    final_stage: &str,
) -> (Value, Value, Vec<SendAttempt>) {
    let profile = tempfile::tempdir().unwrap();
    let model = Model::new().await;
    let (sent, mut attempts) = mpsc::unbounded_channel();
    let local = LinkedDevice {
        aci: Uuid::from_u128(1),
        number: None,
        device: 2,
    };
    let event = parse_envelope(
        local,
        &HashSet::new(),
        &json!({
            "sourceUuid": A, "timestamp": 10,
            "dataMessage": {"message": "hello", "groupInfo": {"groupId": GROUP}}
        }),
    )
    .unwrap();
    let (owner, ingress) = open(&model, profile.path(), &sent, &rows).await;
    let advance = Advance {
        stream: "receive".into(),
        previous: None,
        checkpoint: "10".into(),
    };
    let intake = event
        .clone()
        .submit(&ingress, vec![], Some(advance))
        .await
        .unwrap();
    assert_eq!(intake.receipts[0].disposition, Disposition::Accepted);
    assert!(!intake.receipts[0].repeated);
    // A newly planned part is pending even before its first send.
    let (at, first) = timeout(Duration::from_secs(15), attempts.recv())
        .await
        .unwrap()
        .unwrap();
    let before = part(&owner, initial).await;
    assert_eq!(before["attempt"], 1);
    let deadline = account_retry_at_ms(&ingress);
    if initial == "pending" {
        assert_eq!(before["error"], "rate_limited");
        let delay = BACKOFF.as_millis() as i64;
        assert!((at + delay..=now_ms() + delay).contains(&deadline.unwrap()));
    } else {
        assert_eq!(deadline, None);
    }
    owner.shutdown().await.unwrap();
    assert_eq!(first.effect.recipients, members());
    assert_eq!(first.attempt, 1);
    assert_eq!(first.payload.room.chat, GROUP);
    assert_eq!(first.delivery_id, before["id"]);
    assert!(attempts.is_empty());

    let (reopened, ingress) = open(&model, profile.path(), &sent, &rows).await;
    assert_eq!(
        ingress
            .checkpoint("receive".into())
            .await
            .unwrap()
            .as_deref(),
        Some("10")
    );
    // A slow restart can outlast the delay. Compare the durable deadline in either case.
    assert_eq!(account_retry_at_ms(&ingress), deadline);
    let replay = event.submit(&ingress, vec![], None).await.unwrap();
    assert!(replay.receipts[0].repeated);
    let after = part(&reopened, final_stage).await;
    assert_eq!(before["id"], after["id"]);
    if final_stage == "uncertain" {
        late_receipts(&reopened, &ingress, &first).await;
    }
    assert!(ingress.uncertain_deliveries().await.unwrap().is_empty());
    if final_stage == "partial" {
        // Stay connected beyond the refused member's individual one-second delay.
        assert!(
            timeout(Duration::from_millis(1250), attempts.recv())
                .await
                .is_err()
        );
    }
    let final_status = reopened.messaging_status().await.unwrap();
    assert_eq!(final_status["deliveries"].as_array().unwrap().len(), 1);
    assert_eq!(final_status["deliveries"][0]["id"], first.delivery_id);
    reopened.shutdown().await.unwrap();
    assert_eq!(model.requests().len(), 1);
    let mut sends = vec![first];
    while let Ok((retried, send)) = attempts.try_recv() {
        assert!(retried >= deadline.expect("unexpected retry"));
        sends.push(send);
    }
    (before, after, sends)
}

fn limited(id: &str, seconds: u64) -> Value {
    let mut refused = row(id, "RATE_LIMIT_FAILURE");
    refused["retryAfterSeconds"] = json!(seconds);
    refused
}

#[tokio::test]
async fn an_accepted_member_prevents_a_whole_group_retry_after_restart() {
    for (rows, stage, other) in [
        (
            json!([limited(B, 1), row(A, "SUCCESS")]),
            "partial",
            "rejected",
        ),
        (json!([row(A, "SUCCESS")]), "uncertain", "uncertain"),
    ] {
        let (before, after, sends) = restart(rows, stage, stage).await;
        assert_eq!(sends.len(), 1);
        assert_eq!(after["attempt"], 1);
        assert_eq!(before["recipients"], after["recipients"]);
        assert_eq!(
            after["recipients"][format!("aci:{A}")]["accepted"]["receipt"],
            TIME.to_string()
        );
        assert_eq!(after["recipients"][format!("aci:{B}")], other);
    }
}

#[tokio::test]
async fn a_fully_rate_limited_group_retries_once_after_the_longest_delay() {
    let rows = json!([limited(A, BACKOFF.as_secs()), limited(B, 1)]);
    let (_, after, sends) = restart(rows, "pending", "sent").await;
    assert_eq!(after["attempt"], 2);
    let [first, second] = sends.as_slice() else {
        panic!("expected exactly two sends")
    };
    assert_eq!(second.attempt, 2);
    assert_eq!(second.delivery_id, first.delivery_id);
    assert_eq!(second.payload, first.payload);
    assert_eq!(second.effect.recipients, members());
    for member in members() {
        assert_eq!(
            after["recipients"][member]["accepted"]["receipt"],
            (TIME + 1).to_string()
        );
    }
}
