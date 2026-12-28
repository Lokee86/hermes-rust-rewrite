use super::{store, test_support::Model, *};
use crate::{RunningGateway, Settings, lock};
use mercury_engine::CancellationToken;
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{
    sync::oneshot,
    time::{Instant, sleep, timeout},
};

#[path = "conformance_stock.rs"]
mod stock;
#[path = "conformance_quotes.rs"]
mod quote_conformance;
#[path = "media_conformance.rs"]
mod media_conformance;
#[path = "reply_file_conformance.rs"]
mod reply_file_conformance;
#[path = "protection_conformance.rs"]
mod protection_conformance;
#[path = "effects_conformance.rs"]
mod effects_conformance;
#[path = "import_review_conformance.rs"]
mod import_review_conformance;
#[path = "reconnect_conformance.rs"]
mod reconnect_conformance;

const LIMIT: Duration = Duration::from_secs(12);

#[derive(Clone, Copy)]
enum Transport {
    Poll,
    Push,
}

struct Frame {
    events: Vec<InboundEvent>,
    checkpoint: Option<Advance>,
    answer: oneshot::Sender<Result<IntakeResult, GatewayError>>,
}

struct Sent {
    attempt: SendAttempt,
    ingress: Ingress,
    evidence: Option<oneshot::Sender<DeliveryResult>>,
}

impl Sent {
    fn finish(self, result: DeliveryResult) {
        self.evidence.expect("manual send").send(result).unwrap();
    }
}

#[derive(Clone)]
struct Fixture {
    shape: Transport,
    account: String,
    frames: async_channel::Receiver<Frame>,
    ingress: async_channel::Sender<Ingress>,
    sent: async_channel::Sender<Sent>,
    capabilities: Capabilities,
    manual: bool,
}

struct Driver {
    fixture: Fixture,
    frames: async_channel::Sender<Frame>,
    ingress: async_channel::Receiver<Ingress>,
    sent: async_channel::Receiver<Sent>,
}

impl Driver {
    fn new(shape: Transport, account: &str, manual: bool) -> Self {
        let (push, frames) = async_channel::bounded(16);
        let (ingress, ready) = async_channel::bounded(16);
        let (sent, attempts) = async_channel::bounded(64);
        let fixture = Fixture {
            shape,
            account: account.into(),
            frames,
            ingress,
            sent,
            manual,
            capabilities: Capabilities {
                threads: true,
                attachments: true,
                interactive_prompts: true,
                prompt_text: PromptText {
                    limit: 4_000,
                    escaped: false,
                },
                ..Capabilities::TEXT
            },
        };
        Self {
            fixture,
            frames: push,
            ingress: ready,
            sent: attempts,
        }
    }

    fn config(&self, policy: AccessPolicy) -> AdapterConfig {
        AdapterConfig {
            name: "fixture".into(),
            factory: Arc::new(self.fixture.clone()),
            policy,
        }
    }

    async fn ready(&self) -> Ingress {
        timeout(LIMIT, self.ingress.recv())
            .await
            .expect("adapter did not connect")
            .unwrap()
    }

    async fn push(&self, event: InboundEvent) -> IntakeReceipt {
        self.frame(vec![event], None)
            .await
            .unwrap()
            .receipts
            .remove(0)
    }

    async fn frame(
        &self,
        events: Vec<InboundEvent>,
        checkpoint: Option<Advance>,
    ) -> Result<IntakeResult, GatewayError> {
        let (answer, response) = oneshot::channel();
        self.frames
            .send(Frame {
                events,
                checkpoint,
                answer,
            })
            .await
            .unwrap();
        timeout(LIMIT, response)
            .await
            .expect("adapter did not acknowledge")
            .unwrap()
    }

    async fn sent(&self) -> Sent {
        timeout(LIMIT, self.sent.recv())
            .await
            .expect("reply did not reach adapter")
            .unwrap()
    }
}

impl AdapterFactory for Fixture {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: "fixture".into(),
            version: CONTRACT_VERSION,
            capabilities: self.capabilities,
        }
    }

    fn connect(
        &self,
        _: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        Box::pin(async {
            Ok(VerifiedAdapter {
                account: self.account.clone(),
                adapter: Arc::new(self.clone()),
            })
        })
    }
}

impl Adapter for Fixture {
    fn listen(
        &self,
        ingress: Ingress,
        cancel: CancellationToken,
    ) -> AdapterFuture<'_, ConnectionFailure> {
        Box::pin(async move {
            if self.ingress.send(ingress.clone()).await.is_err() {
                return ConnectionFailure::Stopped;
            }
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => return ConnectionFailure::Stopped,
                    received = self.frames.recv() => {
                        let Ok(frame) = received else { return ConnectionFailure::Stopped };
                        let result = match self.shape {
                            Transport::Poll => ingress.submit(frame.events, frame.checkpoint).await,
                            Transport::Push if frame.events.len() == 1 && frame.checkpoint.is_none() => {
                                ingress.submit(frame.events, None).await
                            }
                            Transport::Push => Err(GatewayError::Invalid),
                        };
                        let _ = frame.answer.send(result);
                    }
                }
            }
        })
    }

    fn prepare(&self, intent: &DeliveryIntent) -> Result<Vec<DeliveryPart>, PreparationFailure> {
        let bodies = match &intent.body {
            DeliveryBody::Reply(message) if message.text.contains('|') => message
                .text
                .split('|')
                .map(|part| DeliveryBody::Reply(Message::text(part)))
                .collect::<Vec<_>>(),
            body => vec![body.clone()],
        };
        Ok(bodies
            .into_iter()
            .enumerate()
            .map(|(index, body)| DeliveryPart {
                room: intent.room.clone(),
                effect: match &body {
                    DeliveryBody::Retire { marker } => Effect { operation: EffectOperation::Retire { marker: marker.clone() }, ..Default::default() },
                    _ => Effect::default(),
                },
                body,
                edit_target: if index == 0 {
                    intent.edit_target.clone()
                } else {
                    None
                },
            })
            .collect())
    }

    fn send(
        &self,
        attempt: SendAttempt,
        ingress: Ingress,
        _: CancellationToken,
    ) -> AdapterFuture<'_, DeliveryResult> {
        Box::pin(async move {
            let receipt = format!("{}:{}", attempt.part, attempt.attempt);
            let (evidence, decision) = self.manual.then(oneshot::channel).unzip();
            let _ = self.sent.send(Sent { attempt, ingress, evidence }).await;
            match decision {
                Some(decision) => decision.await.unwrap_or(DeliveryResult::Uncertain),
                None => DeliveryResult::Confirmed { receipt, editable_message: None },
            }
        })
    }
}

fn policy() -> AccessPolicy {
    AccessPolicy {
        users: ["alice"].into_iter().map(str::to_owned).collect(),
        operators: ["alice"].into_iter().map(str::to_owned).collect(),
        rooms: [(
            "group".into(),
            RoomPolicy {
                mention_required: true,
                per_participant: true,
                tools: false,
                ..RoomPolicy::default()
            },
        )]
        .into_iter()
        .collect(),
        ..Default::default()
    }
}

fn dm(id: &str, chat: &str, text: &str) -> InboundEvent {
    InboundEvent {
        id: id.into(),
        room: Room {
            kind: RoomKind::Direct,
            chat: chat.into(),
            thread: None,
        },
        sender: Sender {
            id: "alice".into(),
            roles: Default::default(),
        },
        reply_anchor: Some(id.into()),
        mentioned: true,
        body: InboundBody::Message(Message::text(text)),
    }
}

fn control(id: &str, chat: &str, action: Control) -> InboundEvent {
    InboundEvent {
        body: InboundBody::Control(action),
        ..dm(id, chat, "")
    }
}

fn advance(previous: Option<&str>, next: &str) -> Advance {
    Advance {
        stream: "inbox".into(),
        previous: previous.map(str::to_owned),
        checkpoint: next.into(),
    }
}

fn confirmed(id: &str) -> DeliveryResult {
    DeliveryResult::Confirmed {
        receipt: id.into(),
        editable_message: None,
    }
}

async fn status(gateway: &RunningGateway, predicate: impl Fn(&Value) -> bool) -> Value {
    let until = Instant::now() + LIMIT;
    loop {
        let value = gateway.messaging_status().await.unwrap();
        if predicate(&value) {
            return value;
        }
        assert!(Instant::now() < until, "missing gateway state: {value}");
        sleep(Duration::from_millis(20)).await;
    }
}

fn input<'a>(state: &'a Value, id: &str) -> Option<&'a Value> {
    state["input"]
        .as_array()?
        .iter()
        .find(|row| row["id"] == id)
}

fn delivery<'a>(state: &'a Value, id: &str, part: u32) -> Option<&'a Value> {
    state["deliveries"]
        .as_array()?
        .iter()
        .find(|row| row["id"] == id && row["part"] == part)
}

async fn applied(gateway: &RunningGateway, id: &str, reason: &str) {
    status(gateway, |state| {
        input(state, id).is_some_and(|row| row["reason"] == reason)
    })
    .await;
}

fn reply(attempt: &SendAttempt) -> &str {
    let DeliveryBody::Reply(message) = &attempt.payload.body else {
        panic!("not a final reply")
    };
    &message.text
}

fn prompt_id(attempt: &SendAttempt) -> &str {
    let DeliveryBody::Prompt { action_id, .. } = &attempt.payload.body else {
        panic!("not an operator prompt")
    };
    action_id
}

use crate::report_fixture::REPORT;

#[tokio::test]
async fn cpa_channel_report_is_operator_only_and_keeps_other_messages_moving() {
    use std::sync::atomic::Ordering;
    mercury_engine::models::register_cliproxyapi(&REPORT);

    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "cpa-account", false);
    let mut access = policy();
    access.users.insert("bob".into());
    let gateway = model.gateway(root.path(), vec![driver.config(access)]).await;
    let ingress = driver.ready().await;
    let report = |id, private| InboundEvent {
        body: InboundBody::Command(Command::Cpa { args: "quota lab devin".into(), private }),
        ..dm(id, "dm", "")
    };

    let mut denied = report("denied-cpa", false);
    denied.sender.id = "bob".into();
    assert_eq!(driver.push(denied).await.disposition, Disposition::Forbidden);
    assert_eq!(REPORT.calls.load(Ordering::SeqCst), 0);

    let public = report("public-cpa", false);
    assert_eq!(driver.push(public.clone()).await.disposition, Disposition::Accepted);
    timeout(LIMIT, REPORT.started.acquire()).await.unwrap().unwrap().forget();
    assert_eq!(driver.push(dm("independent-chat", "other-dm", "hello")).await.disposition, Disposition::Accepted);
    assert_eq!(reply(&driver.sent().await.attempt), "answer hello");
    assert_eq!(model.requests().len(), 1);

    REPORT.release.add_permits(1);
    let response = driver.sent().await.attempt;
    assert_eq!(response.payload.room, public.room);
    let quota = reply(&response);
    assert!(quota.contains("day 41% used") && quota.contains("wk 10% used"));
    assert!(driver.push(public).await.repeated);

    let private = report("private-cpa", true);
    assert_eq!(driver.push(private.clone()).await.disposition, Disposition::Accepted);
    let outcome = timeout(LIMIT, async {
        loop {
            if let Some(outcome) = ingress.invocation_outcome(private.id.clone(), private.room.clone(), private.sender.clone()).await.unwrap() {
                break outcome;
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    assert!(matches!(outcome, InvocationOutcome::CpaReport { text } if text.contains("day 41% used")));
    assert_eq!(REPORT.calls.load(Ordering::SeqCst), 2);
    assert_eq!(model.requests().len(), 1);
    assert!(driver.sent.try_recv().is_err());

    assert_eq!(driver.push(dm("active-turn", "dm", "steer wait")).await.disposition, Disposition::Accepted);
    timeout(LIMIT, async {
        while model.requests().len() < 2 {
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    let busy = report("busy-cpa", true);
    assert_eq!(driver.push(busy.clone()).await.disposition, Disposition::Accepted);
    let outcome = timeout(LIMIT, async {
        loop {
            if let Some(outcome) = ingress.invocation_outcome(busy.id.clone(), busy.room.clone(), busy.sender.clone()).await.unwrap() {
                break outcome;
            }
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    assert_eq!(outcome, InvocationOutcome::CpaReport { text: crate::cpa_status::BUSY.into() });
    assert_eq!(REPORT.calls.load(Ordering::SeqCst), 2);

    let mut idle = report("idle-cpa", false);
    idle.room.chat = "other-dm".into();
    assert_eq!(driver.push(idle).await.disposition, Disposition::Accepted);
    let independent = driver.sent().await.attempt;
    assert_eq!(independent.payload.room.chat, "other-dm");
    assert!(reply(&independent).contains("day 41% used"));
    assert_eq!(REPORT.calls.load(Ordering::SeqCst), 3);
    assert_eq!(model.requests().len(), 2);

    model.release_waiting_turn();
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn polling_checkpoint_deduplicates_and_routes_across_restart() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let poll = Driver::new(Transport::Poll, "poll-account", false);
    let gateway = model
        .gateway(root.path(), vec![poll.config(policy())])
        .await;
    let ingress = poll.ready().await;
    let first = dm("first", "dm", "hello");
    let mut thread = dm("topic", "group", "in the topic");
    thread.room = Room {
        kind: RoomKind::Group,
        chat: "group".into(),
        thread: Some("thread".into()),
    };
    let mut denied = dm("denied", "dm", "private contents");
    denied.sender.id = "intruder".into();

    let got = poll
        .frame(
            vec![first.clone(), first.clone(), thread, denied],
            Some(advance(None, "4")),
        )
        .await
        .unwrap();
    assert_eq!(got.checkpoint.as_deref(), Some("4"));
    assert_eq!(
        ingress.checkpoint("inbox".into()).await.unwrap(),
        Some("4".into())
    );
    assert!(got.receipts[1].repeated);
    assert_eq!(got.receipts[0].route, got.receipts[1].route);
    assert_ne!(got.receipts[0].route, got.receipts[2].route);
    assert_eq!(got.receipts[3].disposition, Disposition::Forbidden);
    assert!(got.receipts[3].route.is_none());
    let first_two = [poll.sent().await, poll.sent().await];
    assert!(
        first_two
            .iter()
            .any(|p| p.attempt.payload.room.thread.as_deref() == Some("thread"))
    );
    assert_eq!(model.requests().len(), 2);
    let before = status(&gateway, |s| {
        input(s, "first").is_some_and(|row| row["state"] == "done")
    })
    .await;
    let first_session = input(&before, "first").unwrap()["session"].clone();
    assert_ne!(first_session, input(&before, "topic").unwrap()["session"]);
    assert!(!before.to_string().contains("private contents"));

    let stale = poll
        .frame(
            vec![dm("stale", "dm", "must not run")],
            Some(advance(None, "99")),
        )
        .await;
    assert_eq!(stale.unwrap_err(), GatewayError::CheckpointChanged);
    assert_eq!(
        ingress.checkpoint("inbox".into()).await.unwrap().as_deref(),
        Some("4")
    );
    gateway.shutdown().await.unwrap();
    assert_eq!(
        ingress.submit(vec![first.clone()], None).await.unwrap_err(),
        GatewayError::StaleConnection
    );

    let restarted = model
        .gateway(root.path(), vec![poll.config(policy())])
        .await;
    let resumed = poll.ready().await;
    assert_eq!(
        resumed.checkpoint("inbox".into()).await.unwrap(),
        Some("4".into())
    );
    let repeat = poll
        .frame(
            vec![
                first,
                dm("first", "dm", "conflict"),
                dm("next", "dm", "follow up"),
            ],
            Some(advance(Some("4"), "6")),
        )
        .await
        .unwrap();
    assert!(repeat.receipts[0].repeated);
    assert_eq!(repeat.receipts[1].disposition, Disposition::Conflict);
    assert_eq!(reply(&poll.sent().await.attempt), "answer follow up");
    let state = status(&restarted, |s| {
        input(s, "next").is_some_and(|row| row["state"] == "done")
    })
    .await;
    assert_eq!(input(&state, "next").unwrap()["session"], first_session);
    assert_eq!(model.requests().len(), 3);
    assert!(input(&state, "stale").is_none());
    assert_eq!(input(&state, "first").unwrap()["conflict"], true);
    assert_eq!(input(&state, "denied").unwrap()["state"], "refused");
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn drain_fences_channel_intake_while_a_committed_send_settles() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let poll = Driver::new(Transport::Poll, "drain-account", true);
    let gateway = model.gateway(root.path(), vec![poll.config(policy())]).await;
    let ingress = poll.ready().await;
    assert_eq!(poll.push(dm("before-drain", "one", "before drain")).await.disposition, Disposition::Accepted);
    let sent = poll.sent().await;
    let delivery_id = sent.attempt.delivery_id.clone();

    {
        let _admissions = lock(&gateway.shared.admissions);
        gateway.shared.admission_paused.cancel();
    }
    let refused = poll.frame(vec![dm("during-drain", "two", "during drain")], Some(Advance {
        stream: "drain".into(),
        previous: None,
        checkpoint: "would-be-next".into(),
    })).await;
    assert!(matches!(refused, Err(GatewayError::TemporarilyUnavailable)));
    assert_eq!(ingress.checkpoint("drain".into()).await.unwrap(), None);
    assert!(timeout(LIMIT, gateway.shared.messaging.drain_pending()).await.unwrap());

    sent.finish(confirmed("drained"));
    status(&gateway, |s| {
        delivery(s, &delivery_id, 0).is_some_and(|part| part["part_state"] == "sent")
    }).await;
    timeout(LIMIT, async {
        while gateway.shared.messaging.drain_pending().await {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the confirmed delivery is still pending during drain");
    assert_eq!(model.requests().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn push_delivery_reconciles_rate_limits_and_uncertainty_in_order() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "push-account", true);
    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    assert_eq!(
        push.push(dm("split", "one", "split")).await.disposition,
        Disposition::Accepted
    );
    let first = push.sent().await;
    let original = first.attempt.delivery_id.clone();
    assert_eq!(first.attempt.part, 0);
    assert_eq!(reply(&first.attempt), "first");
    first.finish(confirmed("platform-first"));
    let second = push.sent().await;
    assert_eq!(second.attempt.part, 1);
    assert_eq!(second.attempt.delivery_id, original);
    // Status polling and restart both consume the retry delay.
    let rate_limited_at = Instant::now();
    second.finish(DeliveryResult::Retryable {
        after: Duration::from_millis(450),
        scope: RetryScope::Destination,
    });
    status(&gateway, |s| {
        delivery(s, &original, 1).is_some_and(|p| p["error"] == "rate_limited")
    })
    .await;
    gateway.shutdown().await.unwrap();

    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    let retry = push.sent().await;
    assert_eq!(retry.attempt.delivery_id, original);
    assert_eq!(retry.attempt.part, 1);
    assert_eq!(retry.attempt.attempt, 2);
    assert!(rate_limited_at.elapsed() >= Duration::from_millis(370));
    retry.finish(DeliveryResult::Uncertain);
    let state = status(&gateway, |s| {
        delivery(s, &original, 1).is_some_and(|p| p["part_state"] == "uncertain")
    })
    .await;
    let connection = state["connections"][0]["identity"]
        .as_str()
        .unwrap()
        .to_owned();
    gateway.shutdown().await.unwrap();

    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    push.push(dm("one-later", "one", "waiting behind receipt"))
        .await;
    push.push(dm("different-room", "two", "independent")).await;
    let other = push.sent().await;
    assert_eq!(other.attempt.payload.room.chat, "two");
    other.finish(DeliveryResult::Rejected);
    assert!(
        !gateway
            .resolve_delivery(
                connection.clone(),
                original.clone(),
                1,
                1,
                DeliveryResolution::Discard
            )
            .await
            .unwrap()
    );
    assert!(
        gateway
            .resolve_delivery(
                connection,
                original.clone(),
                1,
                2,
                DeliveryResolution::Delivered
            )
            .await
            .unwrap()
    );
    let next = push.sent().await;
    assert_eq!(next.attempt.payload.room.chat, "one");
    assert_eq!(reply(&next.attempt), "answer waiting behind receipt");
    next.finish(confirmed("later"));
    status(&gateway, |s| {
        delivery(s, &original, 1).is_some_and(|p| p["part_state"] == "sent")
    })
    .await;
    assert_eq!(model.requests().len(), 3);
    let lost = push
        .push(dm("lost-evidence", "three", "confirmed on platform"))
        .await;
    let sent = push.sent().await;
    let id = sent.attempt.delivery_id.clone();
    sent.finish(DeliveryResult::Uncertain);
    status(&gateway, |s| {
        delivery(s, &id, 0).is_some_and(|p| p["part_state"] == "uncertain")
    })
    .await;
    gateway.shutdown().await.unwrap();

    let restarted = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    let resumed = push.ready().await;
    let [unconfirmed]: [UncertainDelivery; 1] = resumed
        .uncertain_deliveries()
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(unconfirmed.delivery_id, id);
    assert_eq!(unconfirmed.room.chat, "three");
    let mut forged = unconfirmed.clone();
    forged.attempt += 1;
    assert!(
        !resumed
            .reconcile_delivery(forged, confirmed("forged"))
            .await
            .unwrap()
    );
    assert!(
        resumed
            .reconcile_delivery(unconfirmed.clone(), confirmed("platform-evidence"))
            .await
            .unwrap()
    );
    assert!(
        !resumed
            .reconcile_delivery(unconfirmed, confirmed("repeat"))
            .await
            .unwrap()
    );
    let after = status(&restarted, |s| {
        delivery(s, &id, 0).is_some_and(|p| p["part_state"] == "sent")
    })
    .await;
    assert_eq!(
        delivery(&after, &id, 0).unwrap()["route"],
        lost.route.unwrap()
    );
    assert!(
        timeout(Duration::from_millis(200), push.sent.recv())
            .await
            .is_err()
    );
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn channel_room_approval_override_is_reported_while_running_then_profile_mode_at_idle() {
    let root = TempDir::new().unwrap();
    mercury_engine::settings::ProfileSettings::update(
        root.path(),
        json!({"approval_mode":"smart"}).as_object().unwrap(),
    )
    .unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "approval-mode", false);
    let mut access = policy();
    access.direct_tools = true;
    // Account policy says off, but this room explicitly tightens it to manual.
    access.scope.direct.turn.approval = Some(ApprovalPolicy::Off);
    access.scope.rooms.insert(
        "a".into(),
        RoomRules {
            turn: TurnPolicy {
                approval: Some(ApprovalPolicy::Manual),
                ..TurnPolicy::default()
            },
            ..RoomRules::default()
        },
    );
    let gateway = model.gateway(root.path(), vec![push.config(access)]).await;
    push.ready().await;

    push.push(dm("room-override", "a", "approval")).await;
    let ask = push.sent().await;
    assert!(matches!(
        ask.attempt.payload.body,
        DeliveryBody::Prompt {
            prompt: Prompt::Approval { .. },
            ..
        }
    ));
    let state = status(&gateway, |state| {
        input(state, "room-override").is_some_and(|row| row["session"].is_string())
    })
    .await;
    let session_id = input(&state, "room-override").unwrap()["session"]
        .as_str()
        .unwrap();
    let session = gateway.shared.session(session_id).await.unwrap();

    let active = gateway.shared.info(&session);
    assert_eq!(active["approval_mode"], "manual");
    assert_eq!(active["running"], true);
    {
        let view = lock(&session.view);
        let mut updates = view.replay.iter().filter(|event| {
            event["type"] == "session.info" && event["payload"]["running"] == true
        });
        let preparing = updates.next().expect("session info while preparing");
        assert_eq!(preparing["payload"]["approval_mode"], "unknown");
        let executing = updates.next_back().expect("session info after selecting settings");
        assert_eq!(executing["payload"]["approval_mode"], "manual");
    }

    push.push(control(
        "approve-room-override",
        "a",
        Control::Respond {
            action_id: prompt_id(&ask.attempt).to_owned(),
            response: Response::Approve,
        },
    ))
    .await;
    assert!(reply(&push.sent().await.attempt).starts_with("answer"));
    status(&gateway, |state| {
        input(state, "room-override").is_some_and(|row| row["state"] == "done")
    })
    .await;
    let idle = gateway.shared.info(&session);
    assert_eq!(idle["running"], false);
    assert_eq!(idle["approval_mode"], "smart");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn prompt_actions_are_bound_to_actor_route_and_execution() {
    let root = TempDir::new().unwrap();
    mercury_engine::settings::ProfileSettings::update(
        root.path(),
        json!({"approval_mode":"manual"}).as_object().unwrap(),
    )
    .unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "controls", false);
    let mut access = policy();
    access.direct_tools = true;
    access.users.insert("bob".into());
    access.operators.insert("bob".into());
    let gateway = model.gateway(root.path(), vec![push.config(access)]).await;
    push.ready().await;
    push.push(dm("approval", "a", "approval")).await;

    let ask = push.sent().await;
    assert!(matches!(
        ask.attempt.payload.body,
        DeliveryBody::Prompt {
            prompt: Prompt::Approval { .. },
            ..
        }
    ));
    let approval = prompt_id(&ask.attempt).to_owned();
    let forged = control(
        "forged",
        "another-chat",
        Control::Respond {
            action_id: approval.clone(),
            response: Response::Approve,
        },
    );
    push.push(forged).await;
    applied(&gateway, "forged", "stale").await;
    let mut wrong_actor = control(
        "wrong-actor",
        "a",
        Control::Respond {
            action_id: approval.clone(),
            response: Response::Approve,
        },
    );
    wrong_actor.sender.id = "bob".into();
    push.push(wrong_actor).await;
    applied(&gateway, "wrong-actor", "forbidden").await;
    assert_eq!(model.requests().len(), 1);
    let answer = control(
        "approve",
        "a",
        Control::Respond {
            action_id: approval.clone(),
            response: Response::Approve,
        },
    );
    push.push(answer.clone()).await;
    push.push(answer).await;
    let done = push.sent().await;
    assert!(reply(&done.attempt).starts_with("answer"));
    applied(&gateway, "approve", "applied").await;

    push.push(dm("clarify", "a", "clarify")).await;
    let ask = push.sent().await;
    assert!(matches!(&ask.attempt.payload.body,
        DeliveryBody::Prompt { prompt: Prompt::Clarification {choices, ..}, .. } if choices == &["stable", "preview"]));
    push.push(control(
        "old-decision",
        "a",
        Control::Respond {
            action_id: approval,
            response: Response::Deny,
        },
    ))
    .await;
    applied(&gateway, "old-decision", "stale").await;
    push.push(control(
        "answer",
        "a",
        Control::Respond {
            action_id: prompt_id(&ask.attempt).to_owned(),
            response: Response::Clarify("preview".into()),
        },
    ))
    .await;
    assert!(reply(&push.sent().await.attempt).contains("preview"));
    applied(&gateway, "answer", "applied").await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn scoped_account_lease_rejects_second_profile_and_replaced_ingress() {
    let root = TempDir::new().unwrap();
    let profile = root.path().join("profiles").join("other");
    let model = Model::new().await;
    let a = Driver::new(Transport::Push, "same-account", false);
    let first = model.gateway(root.path(), vec![a.config(policy())]).await;
    let ingress = a.ready().await;
    let b = Driver::new(Transport::Poll, "same-account", false);
    let second = model.gateway(&profile, vec![b.config(policy())]).await;
    status(&second, |s| {
        s["connections"][0]["health"] == "account_in_use"
    })
    .await;
    assert!(
        second
            .configure_adapter(AdapterConfig {
                name: "another".into(),
                factory: Arc::new(InvalidVersion),
                policy: policy(),
            })
            .await
            .is_err()
    );
    a.push(dm("shared-id", "chat", "profile one")).await;
    let _ = a.sent().await;
    let before = status(&first, |s| {
        input(s, "shared-id").is_some_and(|row| row["state"] == "done")
    })
    .await;
    a.push(dm("unresolved", "chat", "clarify")).await;
    let source_prompt = a.sent().await;
    let source_action = prompt_id(&source_prompt.attempt).to_owned();
    assert!(first.stop_adapter("fixture").await);
    assert_eq!(
        ingress
            .submit(vec![dm("stale", "chat", "no")], None)
            .await
            .unwrap_err(),
        GatewayError::StaleConnection
    );
    let next = b.ready().await;
    next.report_gap().unwrap();
    status(&second, |s| s["connections"][0]["gap"] == true).await;
    let batch = b
        .frame(
            vec![dm("shared-id", "chat", "profile two")],
            Some(advance(None, "1")),
        )
        .await
        .unwrap();
    assert!(!batch.receipts[0].repeated);
    assert_eq!(reply(&b.sent().await.attempt), "answer profile two");
    b.frame(
        vec![control(
            "cross-profile",
            "chat",
            Control::Respond {
                action_id: source_action,
                response: Response::Clarify("stable".into()),
            },
        )],
        Some(advance(Some("1"), "2")),
    )
    .await
    .unwrap();
    applied(&second, "cross-profile", "stale").await;
    let state = status(&second, |s| {
        input(s, "shared-id").is_some_and(|row| row["state"] == "done")
    })
    .await;
    let first_id = input(&before, "shared-id").unwrap()["session"]
        .as_str()
        .unwrap();
    let second_id = input(&state, "shared-id").unwrap()["session"]
        .as_str()
        .unwrap();
    // The same deterministic session key in two profile databases remains isolated.
    let first_summary = first.shared.library.session(first_id).unwrap();
    let second_summary = second.shared.library.session(second_id).unwrap();
    assert_ne!(first_summary.directory, second_summary.directory);
    let (first_history, _) = mercury_engine::read_conversation(&first_summary.directory).unwrap();
    let (second_history, _) = mercury_engine::read_conversation(&second_summary.directory).unwrap();
    assert_eq!(first_history.turns[0].prompt, "profile one");
    assert_eq!(second_history.turns[0].prompt, "profile two");
    first.shutdown().await.unwrap();
    second.shutdown().await.unwrap();

    let reconnected = model.gateway(&profile, vec![b.config(policy())]).await;
    b.ready().await;
    status(&reconnected, |s| s["connections"][0]["gap"] == true).await;
    reconnected.shutdown().await.unwrap();
}

struct InvalidVersion;

impl AdapterFactory for InvalidVersion {
    fn descriptor(&self) -> Descriptor {
        Descriptor {
            platform: "invalid".into(),
            version: CONTRACT_VERSION + 1,
            capabilities: Capabilities::TEXT,
        }
    }
    fn connect(
        &self,
        _: CancellationToken,
    ) -> AdapterFuture<'_, Result<VerifiedAdapter, ConnectionFailure>> {
        panic!("invalid descriptor must be refused before connect")
    }
}

#[tokio::test]
async fn controls_edit_interrupt_and_redirect_through_native_authority() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "queued-controls", false);
    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    push.push(dm("hold", "a", "hold")).await;
    let active = active_generation(&gateway, "hold").await;
    push.push(dm("later", "a", "original")).await;
    push.push(control(
        "edit",
        "a",
        Control::ReplaceQueued {
            event_id: "later".into(),
            text: "edited later".into(),
        },
    ))
    .await;
    applied(&gateway, "edit", "applied").await;
    push.push(control(
        "wrong-generation",
        "a",
        Control::Interrupt {
            execution_generation: active + 100,
        },
    ))
    .await;
    applied(&gateway, "wrong-generation", "stale").await;
    push.push(control(
        "redirect",
        "a",
        Control::Redirect {
            execution_generation: active,
            text: "redirected".into(),
        },
    ))
    .await;
    applied(&gateway, "redirect", "applied").await;
    assert_eq!(reply(&push.sent().await.attempt), "answer redirected");
    assert_eq!(reply(&push.sent().await.attempt), "answer edited later");

    push.push(dm("steer-wait", "a", "steer wait")).await;
    let active = active_generation(&gateway, "steer-wait").await;
    wait_for_model(&model, "steer wait").await;
    push.push(control(
        "steer",
        "a",
        Control::Steer {
            execution_generation: active,
            text: "steered".into(),
        },
    ))
    .await;
    applied(&gateway, "steer", "applied").await;
    model.release_waiting_turn();
    assert_eq!(reply(&push.sent().await.attempt), "answer steered");

    push.push(dm("hold-stop", "a", "hold")).await;
    let active = active_generation(&gateway, "hold-stop").await;
    push.push(control(
        "interrupt",
        "a",
        Control::Interrupt {
            execution_generation: active,
        },
    ))
    .await;
    applied(&gateway, "interrupt", "applied").await;
    status(&gateway, |s| {
        input(s, "hold-stop").is_some_and(|row| row["state"] == "done")
    })
    .await;
    gateway.shutdown().await.unwrap();
}

async fn active_generation(gateway: &RunningGateway, event: &str) -> u64 {
    let state = status(gateway, |s| {
        input(s, event).is_some_and(|row| row["session"].is_string())
    })
    .await;
    let id = input(&state, event).unwrap()["session"].as_str().unwrap();
    let session = gateway.shared.session(id).await.unwrap();
    let until = Instant::now() + LIMIT;
    loop {
        {
            let view = lock(&session.view);
            if view.running
                && view.authority.receipts.iter().any(|receipt| {
                    receipt.input_id.as_ref().is_some_and(|id| {
                        let connection = state["connections"][0]["identity"].as_str().unwrap();
                        *id == store::key("channel-input", &(connection, event)).unwrap()
                    }) && view.current_admission.as_ref() == Some(&receipt.id)
                })
            {
                return view.generation;
            }
        }
        assert!(Instant::now() < until, "turn {event} did not start");
        sleep(Duration::from_millis(20)).await;
    }
}

async fn wait_for_model(model: &Model, text: &str) {
    let start = Instant::now();
    while !model
        .requests()
        .iter()
        .any(|request| request["messages"].as_array().unwrap().last().unwrap()["content"] == text)
    {
        assert!(start.elapsed() < LIMIT, "model did not see {text}");
        sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn revoked_actor_cannot_claim_queued_work_or_receive_a_reply() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "revocation", false);
    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;

    let route = push
        .push(dm("first", "a", "steer wait"))
        .await
        .route
        .unwrap();
    active_generation(&gateway, "first").await;
    wait_for_model(&model, "steer wait").await;
    push.push(dm("queued", "a", "forbidden after revocation"))
        .await;
    let admitted = status(&gateway, |s| {
        input(s, "queued").is_some_and(|row| row["state"] == "admitted")
    })
    .await;
    let queued = input(&admitted, "queued").unwrap();
    let connection = queued["connection"].as_str().unwrap();
    let session = gateway
        .shared
        .session(queued["session"].as_str().unwrap())
        .await
        .unwrap();
    let key = store::key("channel-input", &(connection, "queued")).unwrap();
    assert_eq!(
        gateway.shared.submission_receipt(&session, &key).unwrap()["status"],
        "queued"
    );
    drop(session);
    gateway
        .set_adapter_policy("fixture", AccessPolicy::default())
        .await
        .unwrap();
    model.release_waiting_turn();

    status(&gateway, |s| {
        input(s, "first").is_some_and(|row| row["state"] == "done")
            && input(s, "queued").is_some_and(|row| row["state"] == "admitted")
            && s["deliveries"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["route"] == route && row["state"] == "pending")
    })
    .await;
    assert!(
        timeout(Duration::from_millis(300), push.sent.recv())
            .await
            .is_err()
    );
    assert_eq!(model.requests().len(), 1);
    gateway.shutdown().await.unwrap();

    let replacement = Driver::new(Transport::Push, "different-account", false);
    let restarted = model
        .gateway(root.path(), vec![replacement.config(policy())])
        .await;
    replacement.ready().await;
    replacement.push(dm("new", "a", "new identity")).await;
    assert_eq!(
        reply(&replacement.sent().await.attempt),
        "answer new identity"
    );
    assert_eq!(model.requests().len(), 2);
    assert!(
        timeout(Duration::from_millis(300), replacement.sent.recv())
            .await
            .is_err()
    );
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn reopens_durable_intake_queue_claim_and_committed_result() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Poll, "restart-stages", false);
    let connection = store::key("connection", &("fixture", "restart-stages")).unwrap();
    let inputs = ["intake", "queued", "claimed", "committed", "sending"].map(|id| dm(id, id, id));
    let routes: Vec<_> = inputs
        .iter()
        .map(|event| store::Route::new(&connection, event.room.clone(), None).unwrap())
        .collect();

    // Record the exact durable boundaries the next gateway owner must reopen.
    // In particular the claimed receipt has no running task to finish it.
    let before = model.gateway(root.path(), vec![]).await;
    let db = store::Store::open(root.path()).unwrap();
    db.intake(
        &connection,
        0,
        inputs
            .iter()
            .cloned()
            .zip(routes.iter().cloned())
            .map(|(event, route)| store::Candidate {
                event,
                decision: Ok(route),
                protection: None,
            })
            .collect(),
        Some(&advance(None, "5")),
    )
    .unwrap()
    .unwrap();
    for index in [1, 2, 3] {
        let event = &inputs[index];
        let route = &routes[index];
        let key = store::key("channel-session", &(&route.id, route.revision)).unwrap();
        let summary = before
            .shared
            .library
            .create_background_session("recovery fixture", &key, |summary| {
                Settings {
                    source: "channel".into(),
                    channel_route: Some(route.id.clone()),
                    creation_key: Some(key.clone()),
                    ..Default::default()
                }
                .save(&summary.directory)
            })
            .unwrap();
        db.bind(route, &summary.id).unwrap();
        let session = before.shared.session(&summary.id).await.unwrap();
        let id = store::key("channel-input", &(&connection, &event.id)).unwrap();
        before
            .shared
            .submit_channel(session.clone(), event.id.clone(), vec![], id.clone())
            .await
            .unwrap();
        db.mark(route, &event.id, "admitted", None).unwrap();
        if index >= 2 {
            let claimed = before
                .shared
                .claim_channel(
                    &session,
                    &id,
                    crate::authority::ChannelExecution::default(),
                )
                .unwrap()
                .unwrap();
            if index == 3 {
                before.shared.spawn_worker(session.clone(), claimed).await;
                timeout(LIMIT, async {
                    while before.shared.submission_receipt(&session, &id).unwrap()["status"]
                        != "terminal"
                    {
                        sleep(Duration::from_millis(20)).await;
                    }
                })
                .await
                .unwrap();
            }
        }
    }
    let route = &routes[4];
    let intent = DeliveryIntent {
        id: "prior-attempt".into(),
        room: route.room.clone(),
        reply_anchor: None,
        edit_target: None,
        body: DeliveryBody::Reply(Message::text("might have reached the platform")),
    };
    db.enqueue(route, &intent).unwrap();
    db.plan(
        &connection,
        &intent.id,
        &[DeliveryPart {
            room: intent.room.clone(),
            body: intent.body.clone(),
            effect: Effect::default(),
            edit_target: None,
        }],
    )
    .unwrap();
    let pending = db.ready_deliveries(&connection, 1).unwrap().remove(0);
    assert_eq!(
        db.claim(&connection, "crashed-generation", &pending, &store::OutboundPolicy {
            now: 1,
            installation: None,
            visibility: EffectVisibility::default(),
            protection: None,
            submitted: false,
            transport: None,
            subsets: false,
            retransmission: false,
        }, true)
            .unwrap()
            .unwrap()
            .attempt,
        1
    );
    db.mark(route, "sending", "done", None).unwrap();
    before.shutdown().await.unwrap();

    let after = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let now = driver.ready().await;
    assert_eq!(
        now.checkpoint("inbox".into()).await.unwrap().as_deref(),
        Some("5")
    );
    let mut replies = Vec::new();
    for _ in 0..3 {
        replies.push(reply(&driver.sent().await.attempt).to_owned());
    }
    replies.sort();
    assert_eq!(
        replies,
        ["answer committed", "answer intake", "answer queued"]
    );
    assert_eq!(model.requests().len(), 3);
    let result = status(&after, |s| {
        input(s, "claimed").is_some_and(|row| row["state"] == "uncertain")
            && delivery(s, &intent.id, 0).is_some_and(|row| row["part_state"] == "uncertain")
    })
    .await;
    let claimed_session = input(&result, "claimed").unwrap()["session"]
        .as_str()
        .unwrap();
    let native = after.shared.session(claimed_session).await.unwrap();
    let receipt = after
        .shared
        .submission_receipt(
            &native,
            &store::key("channel-input", &(&connection, "claimed")).unwrap(),
        )
        .unwrap();

    driver
        .frame(
            vec![dm("behind", "claimed", "after uncertain turn")],
            Some(advance(Some("5"), "6")),
        )
        .await
        .unwrap();
    assert!(
        timeout(Duration::from_millis(200), driver.sent.recv())
            .await
            .is_err()
    );
    let ticket = after.shared.tickets.issue_native().unwrap();
    let client = crate::client::GatewayClient::default();
    client
        .connect_local_grant(&after.http_url(), &ticket)
        .await
        .unwrap();
    client
        .request(
            "session.resume",
            json!({"session_id":claimed_session,"omit_messages":true}),
        )
        .await
        .unwrap();
    client.request("prompt.resolve_unknown", json!({
        "session_id":claimed_session, "admission_id":receipt["admission_id"], "execution_generation":receipt["execution_generation"],
    })).await.unwrap();
    assert_eq!(
        reply(&driver.sent().await.attempt),
        "answer after uncertain turn"
    );
    assert_eq!(model.requests().len(), 4);
    assert!(
        after
            .resolve_delivery(connection, intent.id, 0, 1, DeliveryResolution::Discard)
            .await
            .unwrap()
    );
    after.shutdown().await.unwrap();
}

#[tokio::test]
async fn scheduler_and_signed_webhook_use_the_same_delivery_path() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "producer", false);
    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    let route = push
        .push(dm("route", "destination", "establish route"))
        .await
        .route
        .unwrap();
    assert_eq!(reply(&push.sent().await.attempt), "answer establish route");
    let destination = format!("channel:{route}");
    let job = gateway
        .shared
        .scheduler
        .create(
            mercury_engine::cron::Draft {
                name: "channel routine".into(),
                prompt: "scheduled result".into(),
                schedule: "every 1h".into(),
                deliver: destination.clone(),
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .unwrap();
    gateway
        .shared
        .scheduler
        .claim_gateway_now(&job.id, "adapter-contract-job", chrono::Utc::now())
        .unwrap();
    gateway.shared.scheduler_notify.notify_one();
    let scheduled = push.sent().await;
    assert_eq!(scheduled.attempt.payload.room.chat, "destination");
    assert_eq!(reply(&scheduled.attempt), "answer scheduled result");

    let hook = gateway
        .shared
        .library
        .create_webhook(mercury_library::webhooks::Webhook {
            name: "adapter-webhook".into(),
            prompt: "webhook notification".into(),
            deliver: destination,
            ..Default::default()
        })
        .unwrap();
    let body = r#"{"event":"fixture"}"#;
    let timestamp = chrono::Utc::now().timestamp();
    let signature = mercury_library::webhooks::sign_v2(&hook.secret, timestamp, body.as_bytes());
    let client = reqwest::Client::new();
    let send = || {
        client
            .post(format!("{}/webhooks/{}", gateway.http_url(), hook.name))
            .header("x-webhook-timestamp", timestamp.to_string())
            .header("x-webhook-signature-v2", &signature)
            .header("x-hermes-delivery-id", "webhook-once")
            .body(body)
            .send()
    };
    assert_eq!(send().await.unwrap().status(), 202);
    let webhook = push.sent().await;
    assert_eq!(webhook.attempt.payload.room.chat, "destination");
    assert!(reply(&webhook.attempt).starts_with("answer webhook notification"));
    assert_ne!(webhook.attempt.delivery_id, scheduled.attempt.delivery_id);
    assert_eq!(send().await.unwrap().status(), 202);
    assert!(
        timeout(Duration::from_millis(300), push.sent.recv())
            .await
            .is_err()
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn scheduled_inbox_and_channel_jobs_isolate_destinations_and_sync_across_clients() {
    use mercury_engine::cron::{DeliveryStatus, Draft, RunStatus};
    let root = TempDir::new().unwrap();
    let other_root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "inbox-isolation", false);
    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    let other_gateway = model.gateway(other_root.path(), vec![]).await;
    push.ready().await;
    let route = push
        .push(dm("route", "destination", "create route"))
        .await
        .route
        .unwrap();
    push.sent().await;
    let destination = format!("channel:{route}");

    let make_peer = |id: &str, local_native: bool| super::super::Peer {
        id: id.into(),
        events: Arc::default(),
        stop: tokio_util::sync::CancellationToken::new(),
        canonical: true,
        local_native,
        provider_admin: local_native,
        verified_identity: None,
        member: None,
        principal: None,
        allow_unattached: false,
    };
    let client_a = make_peer("client-a", true);
    let client_b = make_peer("client-b", false);
    let other_client = make_peer("other", true);

    // 1. Schedule one Inbox job and one channel-bound job.
    let inbox_job = gateway.shared.dispatch("cron.manage", &json!({
        "action": "create", "name": "Daily Inbox Digest", "prompt": "inbox summary",
        "schedule": "every 1h", "deliver": "inbox"
    }), &client_a).await.unwrap();
    let inbox_job_id = inbox_job["job_id"].as_str().unwrap().to_owned();
    let channel_job = gateway.shared.dispatch("cron.manage", &json!({
        "action": "create", "name": "Channel Alert", "prompt": "channel alert",
        "schedule": "every 1h", "deliver": destination
    }), &client_a).await.unwrap();
    let channel_job_id = channel_job["job_id"].as_str().unwrap().to_owned();

    gateway.shared.dispatch("cron.manage", &json!({"action": "run", "name": inbox_job_id}), &client_a).await.unwrap();
    let inbox_item = timeout(Duration::from_secs(10), async {
        loop {
            let list = gateway.shared.dispatch("inbox.list", &json!({}), &client_a).await.unwrap();
            if list["items"].as_array().is_some_and(|items| !items.is_empty()) {
                break list;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    assert_eq!(inbox_item["items"].as_array().unwrap().len(), 1);
    assert_eq!(inbox_item["unread_count"], 1);
    let item = &inbox_item["items"][0];
    assert_eq!(item["job_id"], inbox_job_id);
    assert_eq!(item["job_name"], "Daily Inbox Digest");
    assert!(item["output"].as_str().unwrap().contains("answer inbox summary"));
    assert!(item["session_id"].as_str().is_some(), "item links its run chat");
    assert!(item["routine_session_id"].as_str().is_some(), "item links its originating routine chat");
    assert!(timeout(Duration::from_millis(250), push.sent.recv()).await.is_err(), "Inbox job must not emit to external channel");

    // Channel-bound job delivers only to its channel and creates no Inbox item.
    gateway.shared.dispatch("cron.manage", &json!({"action": "run", "name": channel_job_id}), &client_a).await.unwrap();
    let sent = push.sent().await;
    assert_eq!(sent.attempt.payload.room.chat, "destination");
    assert_eq!(reply(&sent.attempt), "answer channel alert");
    assert_eq!(gateway.shared.dispatch("inbox.list", &json!({}), &client_a).await.unwrap()["items"].as_array().unwrap().len(), 1);

    // 2. Two clients on the same profile share read state; another profile cannot see or acknowledge it.
    let item_id = item["id"].as_str().unwrap().to_owned();
    let seen_by_b = gateway.shared.dispatch("inbox.list", &json!({}), &client_b).await.unwrap();
    assert_eq!(seen_by_b["unread_count"], 1);
    assert_eq!(seen_by_b["items"][0]["id"], item_id);

    let ack = gateway.shared.dispatch("inbox.read", &json!({"id": item_id, "read": true}), &client_a).await.unwrap();
    assert_eq!(ack["unread"], false);
    assert_eq!(gateway.shared.dispatch("inbox.list", &json!({}), &client_b).await.unwrap()["unread_count"], 0);

    assert_eq!(other_gateway.shared.dispatch("inbox.list", &json!({}), &other_client).await.unwrap()["items"].as_array().unwrap().len(), 0);
    let foreign_ack = other_gateway.shared.dispatch("inbox.read", &json!({"id": item_id, "read": false}), &other_client).await.unwrap_err();
    assert_eq!(foreign_ack.data["reason"], "not_found");

    // 3. Interrupt an Inbox run after output commits and before publication; restart resolves to one item.
    let pending_job = gateway.shared.scheduler.create(Draft {
        name: "Crash Recovery Brief".into(),
        script: "absent.py".into(),
        no_agent: true,
        deliver: "inbox".into(),
        paused: true,
        ..Default::default()
    }, chrono::Utc::now()).unwrap();
    let pending_claim = gateway.shared.scheduler.claim_gateway_now(&pending_job.id, "crash-inbox-once", chrono::Utc::now()).unwrap();
    gateway.shared.scheduler.begin(&pending_claim, chrono::Utc::now()).unwrap();
    gateway.shared.scheduler.finish_gateway_output(&pending_claim, "recovered inbox result".into(), chrono::Utc::now()).unwrap();
    gateway.shutdown().await.unwrap();
    other_gateway.shutdown().await.unwrap();

    let push_after = Driver::new(Transport::Push, "inbox-isolation", false);
    let restarted = model.gateway(root.path(), vec![push_after.config(policy())]).await;
    restarted.shared.scheduler_notify.notify_one();
    let after = timeout(Duration::from_secs(10), async {
        loop {
            let list = restarted.shared.dispatch("inbox.list", &json!({}), &client_a).await.unwrap();
            if list["items"].as_array().is_some_and(|items| items.len() == 2) {
                break list;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }).await.unwrap();
    assert_eq!(after["unread_count"], 1, "first item stays read, recovered item is unread");
    assert_eq!(after["total_count"], 2);
    assert_eq!(after["offset"], 0);
    let page1 = restarted.shared.dispatch("inbox.list", &json!({"limit": 1, "offset": 0}), &client_a).await.unwrap();
    assert_eq!((page1["items"].as_array().unwrap().len(), page1["next_offset"].as_u64()), (1, Some(1)));
    let page2 = restarted.shared.dispatch("inbox.list", &json!({"limit": 1, "offset": 1}), &client_a).await.unwrap();
    assert_eq!((page2["items"].as_array().unwrap().len(), page2["next_offset"].is_null()), (1, true));
    assert_ne!(page1["items"][0]["id"], page2["items"][0]["id"]);
    assert!(restarted.shared.dispatch("inbox.list", &json!({"offset": -1}), &client_a).await.is_err());
    let recovered_run = restarted.shared.scheduler.runs(&pending_job.id).unwrap().remove(0);
    assert_eq!(recovered_run.status, RunStatus::Completed);
    assert_eq!(recovered_run.delivery.as_ref().map(|d| d.status), Some(DeliveryStatus::Delivered));
    assert!(timeout(Duration::from_millis(250), push_after.sent.recv()).await.is_err());
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn webhook_redelivery_across_restart_produces_one_turn_and_one_routed_effect() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "webhook-restart-dedupe", false);
    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    let route = push
        .push(dm("route", "destination", "create route"))
        .await
        .route
        .unwrap();
    push.sent().await;
    let destination = format!("channel:{route}");

    let hook = gateway
        .shared
        .library
        .create_webhook(mercury_library::webhooks::Webhook {
            name: "deploy-events".into(),
            prompt: "deploy event".into(),
            deliver: destination,
            ..Default::default()
        })
        .unwrap();
    let body = r#"{"event":"deploy","release":"v1"}"#;
    let client = reqwest::Client::new();
    let post = |url: String, ts: i64| {
        let sig = mercury_library::webhooks::sign_v2(&hook.secret, ts, body.as_bytes());
        client
            .post(url)
            .header("x-webhook-timestamp", ts.to_string())
            .header("x-webhook-signature-v2", sig)
            .header("webhook-id", "stable-upstream-1")
            .body(body)
            .send()
    };

    let url = format!("{}/webhooks/{}", gateway.http_url(), hook.name);
    let first = post(url.clone(), chrono::Utc::now().timestamp())
        .await
        .unwrap();
    assert_eq!(first.status(), 202);
    let first_json: Value = first.json().await.unwrap();
    let first_admission = first_json["receipt"]["admission_id"].as_str().unwrap().to_owned();
    let sent = push.sent().await;
    assert_eq!(sent.attempt.payload.room.chat, "destination");
    assert!(reply(&sent.attempt).starts_with("answer deploy event"));

    let retry_before = post(url, chrono::Utc::now().timestamp()).await.unwrap();
    assert_eq!(retry_before.status(), 202);
    let retry_before_json: Value = retry_before.json().await.unwrap();
    assert_eq!(retry_before_json["receipt"]["admission_id"], first_admission);
    assert!(timeout(Duration::from_millis(250), push.sent.recv()).await.is_err());
    gateway.shutdown().await.unwrap();

    // Restart the gateway on the same profile root and redeliver the same upstream ID.
    let push_after = Driver::new(Transport::Push, "webhook-restart-dedupe", false);
    let restarted = model
        .gateway(root.path(), vec![push_after.config(policy())])
        .await;
    push_after.ready().await;
    let retry_url = format!("{}/webhooks/{}", restarted.http_url(), hook.name);
    let retry_after = post(retry_url, chrono::Utc::now().timestamp() + 1)
        .await
        .unwrap();
    assert_eq!(retry_after.status(), 202);
    let retry_after_json: Value = retry_after.json().await.unwrap();
    assert_eq!(retry_after_json["receipt"]["admission_id"], first_admission);
    assert!(
        timeout(Duration::from_millis(300), push_after.sent.recv())
            .await
            .is_err(),
        "restarted gateway must not emit a duplicate routed delivery"
    );
    let saved_hook = restarted.shared.library.webhooks().unwrap().remove(0);
    let session = restarted
        .shared
        .library
        .session(saved_hook.session_id.as_deref().unwrap())
        .unwrap();
    let history = mercury_engine::read_history(&session.directory).unwrap();
    assert_eq!(history.turns.len(), 1, "exactly one admitted turn across restart");
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn webhook_filters_coalescing_and_multi_profile_routes_isolate_destinations() {
    use mercury_library::webhooks::{CoalesceConfig, Webhook, WebhookFilter, sign_v2};
    let root_a = TempDir::new().unwrap();
    let root_b = TempDir::new().unwrap();
    let model = Model::new().await;

    let push_a = Driver::new(Transport::Push, "profile-a-route", false);
    let push_b = Driver::new(Transport::Push, "profile-b-route", false);
    let gw_a = model
        .gateway(root_a.path(), vec![push_a.config(policy())])
        .await;
    let gw_b = model
        .gateway(root_b.path(), vec![push_b.config(policy())])
        .await;
    push_a.ready().await;
    push_b.ready().await;

    let route_a = push_a
        .push(dm("route-a", "alpha-dest", "bind alpha"))
        .await
        .route
        .unwrap();
    push_a.sent().await;
    let route_b = push_b
        .push(dm("route-b", "beta-dest", "bind beta"))
        .await
        .route
        .unwrap();
    push_b.sent().await;

    // Two similarly named routes ("deploys") on two separate profiles with distinct destinations.
    let hook_a = gw_a
        .shared
        .library
        .create_webhook(Webhook {
            name: "deploys".into(),
            prompt: "alpha deploy".into(),
            deliver: format!("channel:{route_a}"),
            filters: vec![WebhookFilter {
                field: Some("ref".into()),
                equals: Some(serde_json::json!("refs/heads/main")),
                ..Default::default()
            }],
            coalesce: Some(CoalesceConfig {
                key: "pr.number".into(),
                // Both signed requests and their durable writes must fit in one burst on busy runners.
                window_seconds: 2.0,
                max_wait_seconds: 5.0,
            }),
            ..Default::default()
        })
        .unwrap();
    let hook_b = gw_b
        .shared
        .library
        .create_webhook(Webhook {
            name: "deploys".into(),
            prompt: "beta deploy".into(),
            deliver: format!("channel:{route_b}"),
            ..Default::default()
        })
        .unwrap();

    let client = reqwest::Client::new();
    let now = chrono::Utc::now().timestamp();
    let post = |base: &str, secret: &str, id: &str, body: &'static str| {
        let sig = sign_v2(secret, now, body.as_bytes());
        client
            .post(format!("{base}/webhooks/deploys"))
            .header("x-webhook-timestamp", now.to_string())
            .header("x-webhook-signature-v2", sig)
            .header("webhook-id", id)
            .body(body)
            .send()
    };

    // Profile B's secret cannot authenticate Profile A's identically named route.
    let cross_profile = post(
        &gw_a.http_url(),
        &hook_b.secret,
        "cross-1",
        r#"{"ref":"refs/heads/main","pr":{"number":9}}"#,
    )
    .await
    .unwrap();
    assert_eq!(cross_profile.status(), 401);

    // A filtered event on Profile A yields no admission and no routed delivery.
    let filtered = post(
        &gw_a.http_url(),
        &hook_a.secret,
        "filtered-1",
        r#"{"ref":"refs/heads/feature","pr":{"number":9}}"#,
    )
    .await
    .unwrap();
    assert_eq!(filtered.status(), 200);
    assert!(timeout(Duration::from_millis(200), push_a.sent.recv()).await.is_err());

    // Rapid distinct events on Profile A coalesce into one routed message on alpha-dest only.
    let ev1 = post(
        &gw_a.http_url(),
        &hook_a.secret,
        "burst-1",
        r#"{"ref":"refs/heads/main","pr":{"number":9},"sha":"first"}"#,
    )
    .await
    .unwrap();
    assert_eq!(ev1.status(), 202);
    let ev2 = post(
        &gw_a.http_url(),
        &hook_a.secret,
        "burst-2",
        r#"{"ref":"refs/heads/main","pr":{"number":9},"sha":"second"}"#,
    )
    .await
    .unwrap();
    assert_eq!(ev2.status(), 202);
    assert_eq!(ev2.json::<Value>().await.unwrap()["coalesced_count"], 2);
    let delivered_a = push_a.sent().await;
    assert_eq!(delivered_a.attempt.payload.room.chat, "alpha-dest");
    assert!(
        reply(&delivered_a.attempt).contains("second")
            && reply(&delivered_a.attempt).contains("2 webhook events"),
        "coalesced reply carries latest event and count: {}",
        reply(&delivered_a.attempt)
    );
    assert!(timeout(Duration::from_millis(250), push_b.sent.recv()).await.is_err());

    // Profile B's identically named route delivers exclusively to beta-dest.
    let ev_b = post(
        &gw_b.http_url(),
        &hook_b.secret,
        "beta-1",
        r#"{"release":"beta-only"}"#,
    )
    .await
    .unwrap();
    assert_eq!(ev_b.status(), 202);
    let delivered_b = push_b.sent().await;
    assert_eq!(delivered_b.attempt.payload.room.chat, "beta-dest");
    assert!(reply(&delivered_b.attempt).contains("beta-only"));
    assert!(timeout(Duration::from_millis(250), push_a.sent.recv()).await.is_err());

    gw_a.shutdown().await.unwrap();
    gw_b.shutdown().await.unwrap();
}

#[tokio::test]
async fn scheduler_recovers_a_committed_script_notification_without_rerunning_the_script() {
    use mercury_engine::cron::{DeliveryStatus, Draft, RunStatus};
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "script-recovery", false);
    let mut gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    let route = push
        .push(dm("route", "destination", "create route"))
        .await
        .route
        .unwrap();
    push.sent().await;

    // Reopen after the outbox commit and before the scheduler recorded completion.
    let scheduler = gateway.scheduler_task.take().unwrap();
    scheduler.abort();
    let _ = scheduler.await;
    assert!(gateway.stop_adapter("fixture").await);
    let store = &gateway.shared.scheduler;
    let job = store
        .create(
            Draft {
                script: "absent.py".into(),
                no_agent: true,
                paused: true,
                deliver: format!("channel:{route}"),
                ..Draft::default()
            },
            chrono::Utc::now(),
        )
        .unwrap();
    let claim = store
        .claim_gateway_now(&job.id, "one-script-run", chrono::Utc::now())
        .unwrap();
    store.begin(&claim, chrono::Utc::now()).unwrap();
    gateway
        .shared
        .messaging
        .notify_route(
            &route,
            &("cron", &claim.run.id),
            "saved script output".into(),
        )
        .unwrap();
    gateway.shutdown().await.unwrap();

    let restarted = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    assert_eq!(reply(&push.sent().await.attempt), "saved script output");
    timeout(LIMIT, async {
        loop {
            let run = restarted.shared.scheduler.runs(&job.id).unwrap().remove(0);
            if !run.status.live() && !run.has_pending_delivery() {
                assert_eq!(run.status, RunStatus::Completed);
                assert_eq!(run.output, "saved script output");
                assert_eq!(run.delivery.unwrap().status, DeliveryStatus::Queued);
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(model.requests().len(), 1);
    assert!(
        timeout(Duration::from_millis(200), push.sent.recv())
            .await
            .is_err()
    );
    restarted.shutdown().await.unwrap();
}

fn saved_fixture_route(root: &Path, connection: &str, chat: &str) -> store::Route {
    let route = store::Route::new(
        connection,
        Room {
            kind: RoomKind::Direct,
            chat: chat.into(),
            thread: None,
        },
        None,
    )
    .unwrap();
    store::Store::open(root)
        .unwrap()
        .write(|tx| super::routes::insert_route(tx, &route))
        .unwrap();
    route
}

fn set_notification_insert_failure(root: &Path, enabled: bool) {
    let db = mercury_engine::db::open(root).unwrap();
    if enabled {
        db.execute_batch(
            "CREATE TRIGGER mercury80_fail_notification_insert
             BEFORE INSERT ON messaging_deliveries
             WHEN NEW.id LIKE 'notification-%'
             BEGIN SELECT RAISE(ABORT, 'fixture notification insert failure'); END;",
        )
        .unwrap();
    } else {
        db.execute_batch("DROP TRIGGER mercury80_fail_notification_insert")
            .unwrap();
    }
}

#[tokio::test]
async fn deleted_saved_routes_keep_script_and_agent_output_and_report_missing_route() {
    use mercury_engine::cron::{Draft, RunStatus, Store};

    let root = TempDir::new().unwrap();
    fs::create_dir(root.path().join("scripts")).unwrap();
    fs::write(
        root.path().join("scripts/report.py"),
        "print('saved script output')\n",
    )
    .unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "missing-route", false);
    let gateway = model.gateway(root.path(), vec![push.config(policy())]).await;
    let ingress = push.ready().await;
    let view = Store::open_view(root.path()).unwrap();
    let scheduler = gateway.shared.scheduler.clone();
    let cases = [
        ("script", "saved script output", Draft {
            script: "report.py".into(),
            no_agent: true,
            prompt: String::new(),
            deliver: String::new(),
            paused: true,
            ..Default::default()
        }),
        ("agent", "answer saved agent output", Draft {
            prompt: "saved agent output".into(),
            paused: true,
            ..Default::default()
        }),
    ];
    let mut claimed = Vec::new();
    for (name, expected, mut draft) in cases {
        let route = saved_fixture_route(root.path(), &ingress.connection, &format!("missing-{name}"));
        draft.deliver = format!("channel:{}", route.id);
        let job = scheduler.create(draft, chrono::Utc::now()).unwrap();
        // This route has no inbound/session/outbox dependents, so the deletion is a real
        // missing-row case rather than a blocked-route policy hold.
        store::Store::open(root.path())
            .unwrap()
            .write(|tx| {
                tx.execute("DELETE FROM messaging_routes WHERE id = ?1", [&route.id])?;
                Ok(())
            })
            .unwrap();
        let claim = scheduler
            .claim_gateway_now(&job.id, &format!("missing-{name}"), chrono::Utc::now())
            .unwrap();
        claimed.push((job, claim, expected));
    }
    gateway.shared.scheduler_notify.notify_one();
    timeout(LIMIT, async {
        loop {
            if claimed.iter().all(|(job, _, _)| {
                view.runs(&job.id).unwrap().first().is_some_and(|run| {
                    if run.status != RunStatus::Completed {
                        return false;
                    }
                    serde_json::to_value(run)
                        .map(|wire| wire["delivery"]["status"] != "pending")
                        .unwrap_or(false)
                })
            }) {
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    for (job, claim, expected) in &claimed {
        let run = view.runs(&job.id).unwrap().remove(0);
        let wire = serde_json::to_value(&run).unwrap();
        assert_eq!(wire["output"].as_str(), Some(*expected));
        assert_eq!(wire["delivery"]["status"], "missing_route");
        let retry = crate::messaging::test_support::dispatch(
            &gateway,
            "cron.trigger",
            &json!({"job_id":job.id,"request_id":claim.run.gateway_request_id.as_deref()}),
            true,
        )
        .await
        .unwrap();
        assert_eq!(retry["run_id"], run.id);
        assert_eq!(retry["status"], "completed");
        assert_eq!(retry["delivery"]["status"], "missing_route");
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn failed_notification_insert_recovers_saved_script_output_once() {
    use mercury_engine::cron::{Draft, RunStatus, Store};

    let root = TempDir::new().unwrap();
    fs::create_dir(root.path().join("scripts")).unwrap();
    fs::write(
        root.path().join("scripts/append_once.py"),
        "from pathlib import Path\np = Path(__file__).with_name('starts')\nn = int(p.read_text()) if p.exists() else 0\np.write_text(str(n + 1))\nprint('saved script output')\n",
    )
    .unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "script-before-outbox", false);
    let mut gateway = model.gateway(root.path(), vec![push.config(policy())]).await;
    push.ready().await;
    let route = push.push(dm("script-recovery-route", "script-recovery", "create route")).await.route.unwrap();
    push.sent().await;
    let view = Store::open_view(root.path()).unwrap();
    let job = gateway
        .shared
        .scheduler
        .create(
            Draft {
                script: "append_once.py".into(),
                no_agent: true,
                deliver: format!("channel:{route}"),
                paused: true,
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .unwrap();
    set_notification_insert_failure(root.path(), true);
    let claim = gateway
        .shared
        .scheduler
        .claim_gateway_now(&job.id, "script-before-outbox", chrono::Utc::now())
        .unwrap();
    gateway.shared.scheduler_notify.notify_one();

    // The fixture must observe a completed execution with pending publication before the
    // trigger is removed; the old scheduler leaves this run live and cannot recover its output.
    let run = timeout(LIMIT, async {
        loop {
            let run = view.runs(&job.id).unwrap().remove(0);
            if run.status == RunStatus::Completed {
                break run;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let wire = serde_json::to_value(&run).unwrap();
    assert_eq!(wire["output"].as_str(), Some("saved script output"));
    assert_eq!(wire["delivery"]["status"], "pending");
    let intent = store::key("notification", &("cron", &claim.run.id)).unwrap();
    assert!(store::Store::open(root.path()).unwrap().notification_text(&route, &intent).unwrap().is_none());
    let scheduler = gateway.scheduler_task.take().unwrap();
    scheduler.abort();
    let _ = scheduler.await;
    gateway.shutdown().await.unwrap();
    set_notification_insert_failure(root.path(), false);

    let restarted = model.gateway(root.path(), vec![push.config(policy())]).await;
    push.ready().await;
    let sent = push.sent().await;
    assert_eq!(reply(&sent.attempt), "saved script output");
    timeout(LIMIT, async {
        loop {
            let run = view.runs(&job.id).unwrap().remove(0);
            if !run.status.live() && !run.has_pending_delivery() {
                assert_eq!(run.id, claim.run.id);
                assert_eq!(run.status, RunStatus::Completed);
                assert_eq!(run.output, "saved script output");
                let wire = serde_json::to_value(&run).unwrap();
                assert_eq!(wire["delivery"]["status"], "queued");
                assert_eq!(wire["delivery"]["intent_id"], intent);
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(sent.attempt.delivery_id, intent);
    assert_eq!(fs::read_to_string(root.path().join("scripts/starts")).unwrap(), "1");
    assert!(timeout(Duration::from_millis(300), push.sent.recv()).await.is_err());
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn blocked_saved_route_keeps_one_held_notification_intent() {
    use mercury_engine::cron::{Draft, RunStatus, Store};

    let root = TempDir::new().unwrap();
    fs::create_dir(root.path().join("scripts")).unwrap();
    fs::write(root.path().join("scripts/held.py"), "print('held script output')\n").unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "held-route", false);
    let gateway = model.gateway(root.path(), vec![push.config(policy())]).await;
    push.ready().await;
    let route = push.push(dm("held-route-seed", "held-route", "create route")).await.route.unwrap();
    push.sent().await;
    store::Store::open(root.path()).unwrap().block_route(&route).unwrap();
    let view = Store::open_view(root.path()).unwrap();
    let job = gateway
        .shared
        .scheduler
        .create(
            Draft {
                script: "held.py".into(),
                no_agent: true,
                deliver: format!("channel:{route}"),
                paused: true,
                ..Default::default()
            },
            chrono::Utc::now(),
        )
        .unwrap();
    let claim = gateway
        .shared
        .scheduler
        .claim_gateway_now(&job.id, "held-route", chrono::Utc::now())
        .unwrap();
    gateway.shared.scheduler_notify.notify_one();
    let run = timeout(LIMIT, async {
        loop {
            let run = view.runs(&job.id).unwrap().remove(0);
            let delivery_settled = serde_json::to_value(&run)
                .map(|wire| wire["delivery"]["status"] != "pending")
                .unwrap_or(false);
            if run.status == RunStatus::Completed && delivery_settled {
                break run;
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(run.id, claim.run.id);
    assert_eq!(run.output, "held script output");
    let wire = serde_json::to_value(&run).unwrap();
    assert_eq!(wire["delivery"]["route"], route);
    assert_eq!(wire["delivery"]["status"], "held");
    let intent = store::key("notification", &("cron", &run.id)).unwrap();
    let status = status(&gateway, |state| {
        delivery(state, &intent, 0).is_none()
            && state["deliveries"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| row["id"] == intent && row["state"] == "pending")
            })
    })
    .await;
    assert_eq!(
        status["deliveries"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["id"] == intent)
            .count(),
        1
    );
    assert!(gateway.shared.messaging.restore_route(route).await.unwrap());
    let sent = push.sent().await;
    assert_eq!(sent.attempt.delivery_id, intent);
    assert_eq!(reply(&sent.attempt), "held script output");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn scheduler_recovers_only_committed_routine_results_after_handoff() {
    use mercury_engine::cron::{DeliveryStatus, Draft, RunStatus};

    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "routine-recovery", false);
    let mut gateway = model.gateway(root.path(), vec![push.config(policy())]).await;
    push.ready().await;
    let route = push.push(dm("route", "destination", "create route")).await.route.unwrap();
    let initial = push.sent().await.attempt.delivery_id;
    status(&gateway, |state| {
        delivery(state, &initial, 0).is_some_and(|part| part["part_state"] == "sent")
    }).await;
    let scheduler = gateway.scheduler_task.take().unwrap();
    scheduler.abort();
    let _ = scheduler.await;
    assert!(gateway.stop_adapter("fixture").await);

    let store = &gateway.shared.scheduler;
    let mut cases = Vec::new();
    for (prompt, committed, notified) in [
        ("committed notification", true, true),
        ("missing notification", true, false),
        ("uncommitted result", false, false),
    ] {
        let now = chrono::Utc::now();
        let job = store.create(Draft {
            prompt: prompt.into(), paused: true, deliver: format!("channel:{route}"),
            ..Draft::default()
        }, now).unwrap();
        let claim = store.claim_gateway_now(&job.id, prompt, now).unwrap();
        let run_chat = gateway.shared.library.create_session(None, None).unwrap();
        store.bind_gateway_session(&claim.run.id, &run_chat.id).unwrap();
        store.begin(&claim, now).unwrap();
        let run_session = gateway.shared.session(&run_chat.id).await.unwrap();
        let submission = format!("cron:{}", claim.run.id);
        gateway.shared.submit_background(run_session.clone(), prompt.into(), submission.clone(), true, None, None)
            .await.unwrap();
        timeout(LIMIT, async {
            loop {
                if gateway.shared.submission_receipt(&run_session, &submission)
                    .is_some_and(|receipt| receipt["status"] == "terminal")
                {
                    break;
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();

        let routine = gateway.shared.library.create_session(None, None).unwrap();
        let routine_session = gateway.shared.session(&routine.id).await.unwrap();
        store.bind_gateway_routine(&claim.run.id, &routine.id).unwrap();
        let turn = crate::read_record(&run_chat.directory).unwrap().history.turns.remove(0);
        let output = format!("answer {prompt}");
        if committed {
            assert!(gateway.shared.try_publish_background_turn(&routine_session, &submission, &turn, || Ok(())).unwrap());
        }
        if notified {
            gateway.shared.messaging.notify_route(&route, &("cron", &claim.run.id), output.clone()).unwrap();
        }
        gateway.shared.handoff_route(&json!({
            "session_id":routine.id,"request_id":"change-owner","expected_route_generation":1,
            "peer":{"agent":"fixture-agent","tenant":"fixture-tenant","actor":"fixture-actor","context_id":"fixture-context"}
        })).await.unwrap();
        cases.push((job.id, claim.run.id, routine.directory, output, committed, notified));
    }
    gateway.shutdown().await.unwrap();

    let restarted = model.gateway(root.path(), vec![push.config(policy())]).await;
    push.ready().await;
    for (job, run_id, routine, output, committed, notified) in &cases {
        let run = timeout(LIMIT, async {
            loop {
                let run = restarted.shared.scheduler.runs(job).unwrap().remove(0);
                if !run.status.live() {
                    break run;
                }
                sleep(Duration::from_millis(20)).await;
            }
        }).await.unwrap();
        if *notified {
            assert_eq!(run.status, RunStatus::Completed);
            assert_eq!(&run.output, output);
            let checkpoint = run.delivery.unwrap();
            assert_eq!(checkpoint.status, DeliveryStatus::Queued);
            assert_eq!(checkpoint.route, route);
            assert_eq!(checkpoint.intent_id.unwrap(), store::key("notification", &("cron", run_id)).unwrap());
        } else {
            assert_eq!(run.status, RunStatus::Failed);
            let error = run.error.unwrap();
            if *committed {
                assert!(error.contains("routine result was saved"));
                assert!(error.contains("Channel delivery was held"));
            } else {
                assert!(error.contains("before the result could be published"));
            }
            assert!(error.contains("changed ownership"));
        }
        assert_eq!(crate::read_record(routine).unwrap().history.turns.len(), usize::from(*committed));
        assert_eq!(
            restarted.shared.messaging.notification_text(&route, &("cron", run_id)).unwrap().as_deref(),
            notified.then_some(output.as_str()),
        );
    }
    assert_eq!(reply(&push.sent().await.attempt), "answer committed notification");
    assert_eq!(model.requests().len(), 4, "recovery must reuse the original executions");
    restarted.shutdown().await.unwrap();
}

#[tokio::test]
async fn progress_edits_only_its_confirmed_platform_message() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let mut push = Driver::new(Transport::Push, "progress", true);
    push.fixture.capabilities.progress = true;
    push.fixture.capabilities.editing = true;
    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    push.push(dm("input", "destination", "steer wait")).await;
    let progress = push.sent().await;
    let DeliveryBody::Progress { reply_id, .. } = &progress.attempt.payload.body else {
        panic!("expected progress")
    };
    let reply_id = reply_id.clone();
    let progress_id = progress.attempt.delivery_id.clone();
    assert!(progress.attempt.payload.edit_target.is_none());
    progress.finish(DeliveryResult::Confirmed {
        receipt: "progress-receipt".into(),
        editable_message: Some("platform-message".into()),
    });
    status(&gateway, |s| {
        delivery(s, &progress_id, 0).is_some_and(|p| p["part_state"] == "sent")
    })
    .await;
    model.release_waiting_turn();
    let response = push.sent().await;
    assert_eq!(response.attempt.delivery_id, reply_id);
    assert_eq!(
        response.attempt.payload.edit_target.as_deref(),
        Some("platform-message")
    );
    assert_eq!(reply(&response.attempt), "Working");
    response.finish(confirmed("edit-receipt"));
    status(&gateway, |s| {
        delivery(s, &reply_id, 0).is_some_and(|p| p["part_state"] == "sent")
    })
    .await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn lost_mapped_session_waits_for_owner_to_restore_its_route() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "restore", false);
    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;
    let route = push
        .push(dm("original", "destination", "original session"))
        .await
        .route
        .unwrap();
    assert_eq!(reply(&push.sent().await.attempt), "answer original session");
    let before = status(&gateway, |s| {
        input(s, "original").is_some_and(|row| row["state"] == "done")
    })
    .await;
    let previous = input(&before, "original").unwrap()["session"]
        .as_str()
        .unwrap();
    let ticket = gateway.shared.tickets.issue_native().unwrap();
    let owner = crate::client::GatewayClient::default();
    owner
        .connect_local_grant(&gateway.http_url(), &ticket)
        .await
        .unwrap();
    owner
        .request(
            "catalog.session.set",
            json!({ "session_id":previous, "archived":true }),
        )
        .await
        .unwrap();
    owner
        .request("catalog.session.delete", json!({ "session_id":previous }))
        .await
        .unwrap();

    push.push(dm("blocked", "destination", "pending until restoration"))
        .await;
    let blocked = status(&gateway, |s| {
        input(s, "blocked").is_some_and(|row| row["state"] == "blocked")
    })
    .await;
    assert_eq!(input(&blocked, "blocked").unwrap()["session"], previous);
    assert_eq!(
        input(&blocked, "blocked").unwrap()["reason"],
        "route_unavailable"
    );
    assert_eq!(model.requests().len(), 1);
    assert_eq!(
        owner
            .request("messaging.restore_route", json!({"route":route}))
            .await
            .unwrap()["restored"],
        true
    );
    assert_eq!(
        reply(&push.sent().await.attempt),
        "answer pending until restoration"
    );
    let restored = status(&gateway, |s| {
        input(s, "blocked").is_some_and(|row| row["state"] == "done")
    })
    .await;
    assert_ne!(input(&restored, "blocked").unwrap()["session"], previous);
    assert_eq!(input(&restored, "blocked").unwrap()["route"], route);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn attachment_and_reply_artifact_stay_with_the_verified_account() {
    let root = TempDir::new().unwrap();
    mercury_engine::settings::ProfileSettings::update(
        root.path(),
        json!({"approval_mode":"off"}).as_object().unwrap(),
    )
    .unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "media", true);
    let mut access = policy();
    access.direct_tools = true;
    let gateway = model.gateway(root.path(), vec![push.config(access)]).await;
    let ingress = push.ready().await;
    let metadata = dm("attachment", "destination", "");
    let grant = ingress.authorize_media(
        MediaSource::from(&metadata),
        AttachmentManifest { name: "note.txt".into(), size: Some(11), sha256: None },
        MediaPurpose::Attachment,
        Duration::from_secs(10),
    ).await.unwrap();
    let attachment = ingress
        .stage_attachment(grant, || async { Ok(&b"staged text"[..]) })
        .await
        .unwrap();
    let input = InboundEvent {
        body: InboundBody::Message(Message {
            text: "read this".into(),
            attachments: vec![attachment],
        }),
        ..dm("attachment", "destination", "")
    };
    assert_eq!(push.push(input).await.disposition, Disposition::Accepted);
    let received = push.sent().await;
    assert_eq!(reply(&received.attempt), "answer attachment");
    received.finish(confirmed("attachment-reply"));
    assert!(model.requests()[0].to_string().contains("staged text"));
    push.push(dm("artifact", "destination", "write artifact"))
        .await;
    let artifact = push.sent().await;
    let DeliveryBody::Reply(message) = &artifact.attempt.payload.body else {
        panic!("expected an artifact reply")
    };
    assert_eq!(message.text, "saved");
    let file = &message.attachments[0];
    assert_eq!(file.name(), "result.txt");
    assert_eq!(
        ingress
            .reply_artifact(&artifact.attempt, file)
            .await
            .unwrap(),
        b"scoped artifact"
    );
    let mut forged = artifact.attempt.clone();
    forged.attempt += 1;
    assert_eq!(
        ingress.reply_artifact(&forged, file).await.unwrap_err(),
        GatewayError::Forbidden
    );
    artifact.finish(confirmed("artifact-reply"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn withdrawing_a_queued_member_frees_the_shared_conversation() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "withdrawal", false);
    let mut access = policy();
    access.users.insert("bob".into());
    access.rooms.get_mut("group").unwrap().per_participant = false;
    let gateway = model.gateway(root.path(), vec![push.config(access.clone())]).await;
    push.ready().await;
    let group = |id, actor: &str, text| {
        let mut event = dm(id, "group", text);
        event.room.kind = RoomKind::Group;
        event.sender.id = actor.to_owned();
        event
    };
    push.push(group("active", "alice", "steer wait")).await;
    status(&gateway, |s| input(s,"active").is_some_and(|i| i["state"]=="admitted")).await;
    push.push(group("removed", "bob", "queued")).await;
    status(&gateway, |s| input(s,"removed").is_some_and(|i| i["state"]=="admitted")).await;
    access.users.remove("bob");
    gateway.set_adapter_policy("fixture", access).await.unwrap();
    model.release_waiting_turn();
    let _first = push.sent().await;
    push.push(group("next","alice","still allowed")).await;
    assert_eq!(reply(&push.sent().await.attempt), "answer still allowed");
    let state = gateway.messaging_status().await.unwrap();
    assert_eq!(input(&state,"removed").unwrap()["state"], "refused");
    assert_eq!(model.requests().len(), 2);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn expiry_discards_a_held_final_and_delivers_the_following_reply() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "expired", false);
    let gateway = model.gateway(root.path(), vec![push.config(policy())]).await;
    let ingress = push.ready().await;
    let held = dm("held","destination","steer wait");
    push.push(held.clone()).await;
    status(&gateway, |s| input(s,"held").is_some_and(|i| i["state"]=="admitted")).await;
    let deadline = runtime::now() + 300;
    let action = ingress.defer_result(held.id, held.room.clone(), held.sender.clone(), deadline).await.unwrap();
    sleep(Duration::from_millis(360)).await;
    model.release_waiting_turn();
    push.push(dm("next","destination","send this")).await;
    assert_eq!(reply(&push.sent().await.attempt), "answer send this");
    let fetch = InboundEvent { body:InboundBody::Command(Command::FetchResult {action:action.id.clone()}), ..dm("fetch","destination","") };
    push.push(fetch.clone()).await;
    status(&gateway, |s| input(s,"fetch").is_some_and(|i| i["state"]=="done")).await;
    assert_eq!(ingress.invocation_outcome(fetch.id.clone(), fetch.room.clone(), fetch.sender.clone()).await.unwrap(),Some(InvocationOutcome::Expired));
    assert!(!ingress.release_result(action.id, fetch.id, fetch.room, fetch.sender).await.unwrap());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn progress_confirmed_after_interruption_retires_the_original_marker() {
    interrupted_progress(false).await;
}

#[tokio::test]
async fn progress_confirmed_after_interruption_uses_the_reconnected_adapter() {
    interrupted_progress(true).await;
}

async fn interrupted_progress(reconnect: bool) {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let mut push = Driver::new(Transport::Push, "progress-stop", true);
    push.fixture.capabilities.progress = true;
    push.fixture.capabilities.editing = true;
    push.fixture.capabilities.effects.durable_presentation = true;
    let gateway = model.gateway(root.path(), vec![push.config(policy())]).await;
    let first = push.ready().await;
    if reconnect {
        gateway.configure_adapter(push.config(policy())).await.unwrap();
    }
    let event = dm("held","destination","hold");
    push.push(event.clone()).await;
    let working = push.sent().await;
    if reconnect {
        assert_eq!(first.active_execution(&event.room, &event.sender).await, Err(GatewayError::StaleConnection));
    }
    // The first listener can be replaced before this marker reaches the adapter.
    let generation = working.ingress.active_execution(&event.room, &event.sender).await.unwrap().unwrap();
    push.push(control("stop","destination",Control::Interrupt {execution_generation:generation})).await;
    status(&gateway, |s| input(s,"held").is_some_and(|i| i["state"]=="done")).await;
    let id = working.attempt.delivery_id.clone();
    working.finish(DeliveryResult::Confirmed { receipt:"receipt".into(), editable_message:Some("marker".into()) });
    let cleanup = push.sent().await;
    assert!(matches!(&cleanup.attempt.payload.body, DeliveryBody::Retire{marker} if marker.delivery == id && marker.part == 0));
    cleanup.finish(confirmed("retired"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_publishes_a_completed_webhook_outside_the_display_log() {
    use mercury_library::webhooks::{Delivery, Webhook};
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "recover-hook", false);
    let gateway = model.gateway(root.path(), vec![push.config(policy())]).await;
    push.ready().await;
    let route = push.push(dm("route", "destination", "establish route")).await.route.unwrap();
    let _initial = push.sent().await;
    let library = &gateway.shared.library;
    let hook = library.create_webhook(Webhook {
        name:"recover".into(), deliver:format!("channel:{route}"), ..Default::default()
    }).unwrap();
    let summary = library.create_background_session("Webhook fixture", "webhook-fixture", |_| Ok(())).unwrap();
    let session = gateway.shared.session(&summary.id).await.unwrap();
    library.record_delivery_checked(&hook.name,&hook.secret,Delivery {id:Some("first".into()),status:"received".into(),..Default::default()},Some(summary.id)).unwrap();
    let id = "webhook:recover:first";
    gateway.shared.submit_background(session.clone(), "durable reply".into(), id.into(), true, None, None).await.unwrap();
    timeout(LIMIT, async {
        while !gateway.shared.submission_receipt(&session,id).is_some_and(|r| r["status"]=="terminal") {
            sleep(Duration::from_millis(20)).await;
        }
    }).await.unwrap();
    for n in 0..20 {
        library.record_delivery_checked(&hook.name,&hook.secret,Delivery {
            id:Some(format!("later-{n}")),status:"ran (complete)".into(),..Default::default()
        },None).unwrap();
    }
    drop(session);
    gateway.shutdown().await.unwrap();
    let restarted = model.gateway(root.path(),vec![push.config(policy())]).await;
    push.ready().await;
    assert_eq!(reply(&push.sent().await.attempt),"answer durable reply");
    restarted.shutdown().await.unwrap();
    let again = model.gateway(root.path(),vec![push.config(policy())]).await;
    push.ready().await;
    assert!(timeout(Duration::from_millis(400),push.sent.recv()).await.is_err());
    again.shutdown().await.unwrap();
}
