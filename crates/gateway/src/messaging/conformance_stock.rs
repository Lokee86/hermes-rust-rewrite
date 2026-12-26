use super::*;

fn expires() -> i64 {
    chrono::Utc::now().timestamp_millis() + 60_000
}

fn handoff(id: &str, items: Vec<InboundEvent>, advance: Option<Advance>) -> Handoff {
    Handoff {
        id: id.into(),
        items: items
            .into_iter()
            .map(|event| HandoffItem {
                event,
                preparation: None,
            })
            .collect(),
        advance,
    }
}

#[tokio::test]
async fn pending_text_before_reset_remains_ordinary_input() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Poll, "reset-order", false);
    let gateway = model.gateway(root.path(), vec![driver.config(policy())]).await;
    let ingress = driver.ready().await;
    let reset = InboundEvent {
        body: InboundBody::Command(Command::Reset),
        ..dm("reset", "one", "")
    };
    // Controls are processed first, even when earlier text arrived in the same batch.
    ingress.stage_handoff(handoff("batch", vec![dm("earlier", "one", "yes"), reset.clone()],
        Some(advance(None, "next")))).await.unwrap();
    applied(&gateway, "reset", "command_complete").await;
    assert_eq!(ingress.invocation_outcome(reset.id, reset.room, reset.sender).await.unwrap(),
        Some(InvocationOutcome::Busy));
    assert_eq!(reply(&driver.sent().await.attempt), "answer yes");
    assert_eq!(model.requests().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn durable_preparation_orders_routes_and_reopens_before_hydration() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Poll, "durable-handoff", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let mut batch = handoff(
        "batch",
        vec![dm("deferred", "one", "")],
        Some(advance(None, "next")),
    );
    batch.items[0].preparation = Some(Preparation {
        token: "source-transfer".into(),
        purpose: PreparationPurpose::Body,
        expires_ms: expires(),
        protection: None,
    });
    let staged = ingress.stage_handoff(batch.clone()).await.unwrap();
    assert_eq!(staged.checkpoint.as_deref(), Some("next"));
    assert_eq!(staged.receipts[0].disposition, Disposition::Deferred);
    driver.push(dm("later", "one", "later")).await;
    driver.push(dm("other", "two", "other")).await;
    assert_eq!(reply(&driver.sent().await.attempt), "answer other");
    assert!(driver.sent.try_recv().is_err());

    gateway.shutdown().await.unwrap();
    let resumed = Driver::new(Transport::Poll, "durable-handoff", false);
    let gateway = model
        .gateway(root.path(), vec![resumed.config(policy())])
        .await;
    let ingress = resumed.ready().await;
    let repeat = ingress.stage_handoff(batch.clone()).await.unwrap();
    assert!(repeat.receipts[0].repeated);
    assert_eq!(repeat.receipts[0].disposition, Disposition::Deferred);
    let mut conflict = batch;
    conflict.items[0].preparation.as_mut().unwrap().token = "different".into();
    assert_eq!(
        ingress.stage_handoff(conflict).await.unwrap_err(),
        GatewayError::Conflict
    );
    assert_eq!(
        ingress.pending_preparations().await.unwrap()[0].event.id,
        "deferred"
    );
    assert_eq!(
        ingress
            .complete_preparation("deferred".into(), "forged".into(), Message::text("invalid"))
            .await
            .unwrap_err(),
        GatewayError::Forbidden
    );
    let done = ingress
        .complete_preparation(
            "deferred".into(),
            "source-transfer".into(),
            Message::text("hydrated"),
        )
        .await
        .unwrap();
    assert_eq!(done.disposition, Disposition::Accepted);
    assert!(
        ingress
            .complete_preparation(
                "deferred".into(),
                "source-transfer".into(),
                Message::text("hydrated")
            )
            .await
            .unwrap()
            .repeated
    );
    assert_eq!(
        ingress
            .complete_preparation(
                "deferred".into(),
                "source-transfer".into(),
                Message::text("different")
            )
            .await
            .unwrap_err(),
        GatewayError::Conflict
    );
    assert_eq!(reply(&resumed.sent().await.attempt), "answer hydrated");
    assert_eq!(reply(&resumed.sent().await.attempt), "answer later");
    assert_eq!(model.requests().len(), 3);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn leased_acknowledgement_waits_for_preparation_and_uses_the_latest_token() {
    use AcknowledgementOperation::{Acknowledge, Extend};
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "leased-intake", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let item = HandoffItem {
        event: dm("lease-event", "one", ""),
        preparation: Some(Preparation {
            token: "stable-source".into(),
            purpose: PreparationPurpose::Body,
            expires_ms: expires(),
            protection: None,
        }),
    };
    let lease = |token: &str, bytes| AcknowledgementLease {
        token: token.into(),
        expires_ms: expires(),
        payload_bytes: bytes,
    };
    ingress
        .submit(Vec::new(), Some(advance(None, "baseline")))
        .await
        .unwrap();
    ingress
        .begin_repair(RepairWindow {
            id: "open-gap".into(),
            stream: "inbox".into(),
            room: item.event.room.clone(),
            last_committed: "baseline".into(),
            expires_ms: expires(),
            limit: 8,
        })
        .await
        .unwrap();
    assert!(matches!(
        ingress
            .stage_leased_input(item.clone(), lease("precommit-token", 10))
            .await,
        Err(GatewayError::TemporarilyUnavailable)
    ));
    assert!(input(&gateway.messaging_status().await.unwrap(), "lease-event").is_none());
    ingress
        .finish_repair("open-gap".into(), None)
        .await
        .unwrap();

    let first = ingress
        .stage_leased_input(item.clone(), lease("first-token", 16 * 1024 * 1024))
        .await
        .unwrap();
    assert_eq!(first.receipt.disposition, Disposition::Deferred);
    assert_eq!(first.token_for(Acknowledge).await.unwrap(), None);
    assert_eq!(first.token_for(Extend).await.unwrap(), Some("first-token"));
    assert!(first.record_extension(expires() + 60_000).await.unwrap());
    let other = HandoffItem {
        event: dm("bounded", "two", "later"),
        preparation: None,
    };
    assert!(matches!(
        ingress
            .stage_leased_input(other, lease("over-budget", 1))
            .await,
        Err(GatewayError::TemporarilyUnavailable)
    ));
    let latest = ingress
        .stage_leased_input(item.clone(), lease("latest-token", 10))
        .await
        .unwrap();
    assert!(latest.receipt.repeated);
    assert_eq!(first.token_for(Extend).await.unwrap(), None);
    assert_eq!(
        ingress
            .authorize_preparation("lease-event".into(), "forged".into())
            .await,
        Err(GatewayError::Forbidden)
    );
    ingress
        .authorize_preparation("lease-event".into(), "stable-source".into())
        .await
        .unwrap();
    ingress
        .complete_preparation(
            "lease-event".into(),
            "stable-source".into(),
            Message::text("ready"),
        )
        .await
        .unwrap();
    assert_eq!(latest.token_for(Extend).await.unwrap(), None);
    assert_eq!(
        latest.token_for(Acknowledge).await.unwrap(),
        Some("latest-token")
    );
    let send = driver.sent().await;
    status(&gateway, |state| {
        delivery(state, &send.attempt.delivery_id, 0).is_some_and(|row| row["part_state"] == "sent")
    })
    .await;
    gateway.shutdown().await.unwrap();

    let driver = Driver::new(Transport::Push, "leased-intake", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    assert_eq!(
        latest.token_for(Acknowledge).await,
        Err(GatewayError::StaleConnection)
    );
    let repeat = ingress
        .stage_leased_input(item, lease("after-restart", 10))
        .await
        .unwrap();
    assert!(repeat.receipt.repeated);
    assert_eq!(repeat.receipt.disposition, Disposition::Accepted);
    assert_eq!(
        repeat.token_for(Acknowledge).await.unwrap(),
        Some("after-restart")
    );
    assert_eq!(model.requests().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn compatible_burst_keeps_original_identities_and_separates_same_text_events() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "bursts", false);
    let mut access = policy();
    access.users.insert("bob".into());
    let gateway = model
        .gateway(root.path(), vec![driver.config(access.clone())])
        .await;
    let ingress = driver.ready().await;
    let mut first = dm("one", "chat", "line");
    first.reply_anchor = None;
    let mut second = dm("two", "chat", "line");
    second.reply_anchor = None;
    let group = handoff(
        "two-items",
        vec![first.clone(), second.clone()],
        Some(advance(None, "observed")),
    );
    let mut different = second.clone();
    different.sender.id = "bob".into();
    assert_eq!(
        ingress
            .stage_text_burst(handoff("different-sender", vec![first, different], None))
            .await
            .unwrap_err(),
        GatewayError::Invalid
    );
    let result = ingress.stage_text_burst(group.clone()).await.unwrap();
    assert_eq!(result.receipts[0].disposition, Disposition::Accepted);
    assert_eq!(result.receipts[1].disposition, Disposition::Coalesced);
    let sent = driver.sent().await;
    assert_eq!(reply(&sent.attempt), "answer line\nline");
    status(&gateway, |state| {
        delivery(state, &sent.attempt.delivery_id, 0).is_some_and(|row| row["part_state"] == "sent")
    })
    .await;
    gateway.shutdown().await.unwrap();

    let driver = Driver::new(Transport::Push, "bursts", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(access)])
        .await;
    let ingress = driver.ready().await;
    let repeat = ingress.stage_text_burst(group).await.unwrap();
    assert!(repeat.receipts.iter().all(|receipt| receipt.repeated));
    assert_eq!(repeat.checkpoint.as_deref(), Some("observed"));
    let mut separate = second.clone();
    separate.id = "three".into();
    let result = ingress
        .submit(
            vec![second, separate],
            Some(advance(Some("observed"), "later")),
        )
        .await
        .unwrap();
    assert_eq!(result.receipts[0].disposition, Disposition::Coalesced);
    assert!(result.receipts[0].repeated);
    assert_eq!(result.receipts[1].disposition, Disposition::Accepted);
    assert_eq!(reply(&driver.sent().await.attempt), "answer line");
    assert_eq!(model.requests().len(), 2);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn repair_merges_live_and_history_in_source_order_after_restart() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Poll, "repair", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    driver
        .frame(
            vec![dm("baseline", "room", "baseline")],
            Some(advance(None, "known")),
        )
        .await
        .unwrap();
    driver.sent().await;
    let older = dm("earlier", "room", "earlier");
    let newer = dm("newer", "room", "newer");
    let window = RepairWindow {
        id: "gap".into(),
        stream: "inbox".into(),
        room: older.room.clone(),
        last_committed: "known".into(),
        expires_ms: expires(),
        limit: 8,
    };
    ingress.begin_repair(window).await.unwrap();
    let first = RepairPage {
        id: "first".into(),
        previous: None,
        items: vec![RepairItem {
            source_order: 20,
            event: newer.clone(),
        }],
    };
    ingress
        .stage_repair_page("gap".into(), first.clone())
        .await
        .unwrap();
    assert_eq!(
        ingress.submit(vec![newer.clone()], None).await.unwrap_err(),
        GatewayError::CheckpointChanged
    );
    assert!(driver.sent.try_recv().is_err());
    gateway.shutdown().await.unwrap();
    let driver = Driver::new(Transport::Poll, "repair", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    assert_eq!(ingress.pending_repairs().await.unwrap()[0].staged, 1);
    assert_eq!(
        ingress
            .stage_repair_page("gap".into(), first)
            .await
            .unwrap()
            .staged,
        1
    );
    let second = RepairPage {
        id: "second".into(),
        previous: Some("first".into()),
        items: vec![
            RepairItem {
                source_order: 10,
                event: older,
            },
            RepairItem {
                source_order: 20,
                event: newer,
            },
        ],
    };
    assert_eq!(
        ingress
            .stage_repair_page("gap".into(), second)
            .await
            .unwrap()
            .staged,
        2
    );
    let recovered = ingress
        .finish_repair("gap".into(), Some(advance(Some("known"), "repaired")))
        .await
        .unwrap();
    assert!(!recovered.gap);
    assert_eq!(recovered.checkpoint.as_deref(), Some("repaired"));
    assert_eq!(reply(&driver.sent().await.attempt), "answer earlier");
    assert_eq!(reply(&driver.sent().await.attempt), "answer newer");
    assert_eq!(model.requests().len(), 3);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn attributed_producer_result_keeps_its_original_audience() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "attributed-results", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let input = driver
        .push(dm("original", "private", "scoped result"))
        .await;
    let source_route = input.route.unwrap();
    let source = driver.sent().await.attempt.delivery_id;
    status(&gateway, |state| {
        delivery(state, &source, 0).is_some_and(|row| row["part_state"] == "sent")
    })
    .await;
    let other = dm("other", "different", "unrelated");
    let other_route = ingress
        .verify_destination(other.room.clone(), expires())
        .await
        .unwrap();

    let withheld = gateway
        .publish_messaging_result(&source, &other_route, "external-audience")
        .unwrap();
    assert_eq!(
        gateway
            .publish_messaging_result(&source, &other_route, "external-audience")
            .unwrap(),
        withheld
    );
    let published = gateway
        .publish_messaging_result(&source, &source_route, "original-audience")
        .unwrap();
    let delivery = driver.sent().await;
    assert_eq!(delivery.attempt.delivery_id, published);
    assert_eq!(delivery.attempt.payload.room.chat, "private");
    assert_eq!(reply(&delivery.attempt), "answer scoped result");
    driver.push(other).await;
    assert_eq!(reply(&driver.sent().await.attempt), "answer unrelated");
    gateway.shutdown().await.unwrap();

    let driver = Driver::new(Transport::Push, "attributed-results", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    driver.ready().await;
    assert_eq!(
        gateway
            .publish_messaging_result(&source, &other_route, "external-audience")
            .unwrap(),
        withheld
    );
    let state = gateway.messaging_status().await.unwrap();
    let held = state["deliveries"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == withheld)
        .unwrap();
    assert_eq!(held["state"], "blocked");
    assert_eq!(held["error"], "source_audience_unauthorized");
    assert_eq!(model.requests().len(), 2);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn verified_input_aliases_share_one_receipt_and_cannot_merge_unrelated_inputs() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "logical-inputs", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let observe = |id| {
        let mut event = dm(id, "chat", "same text");
        event.reply_anchor = Some("verified-anchor".into());
        event
    };
    let logical = InputAlias {
        namespace: "message".into(),
        id: "message-one".into(),
    };
    let first = ingress
        .submit_aliased(observe("received"), vec![logical.clone()], None)
        .await
        .unwrap();
    let first = &first.receipts[0];
    assert_eq!(first.disposition, Disposition::Accepted);
    let first_send = driver.sent().await;
    status(&gateway, |state| {
        delivery(state, &first_send.attempt.delivery_id, 0)
            .is_some_and(|row| row["part_state"] == "sent")
    })
    .await;
    let repeat = ingress
        .submit_aliased(observe("published"), vec![logical.clone()], None)
        .await
        .unwrap();
    assert!(repeat.receipts[0].repeated);
    assert_eq!(repeat.receipts[0].id, first.id);
    gateway.shutdown().await.unwrap();

    let driver = Driver::new(Transport::Push, "logical-inputs", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    assert!(driver.push(observe("published")).await.repeated);
    assert_eq!(
        driver.push(observe("separate")).await.disposition,
        Disposition::Accepted
    );
    let other = driver.sent().await;
    assert_eq!(reply(&other.attempt), "answer same text");
    let conflict = || ingress.submit_aliased(observe("separate"), vec![logical.clone()], None);
    let first_conflict = conflict().await.unwrap();
    assert_eq!(
        first_conflict.receipts[0].disposition,
        Disposition::Conflict
    );
    assert!(!first_conflict.receipts[0].repeated);
    assert!(conflict().await.unwrap().receipts[0].repeated);
    assert_eq!(model.requests().len(), 2);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn timed_poll_reopens_an_inclusive_boundary_and_keeps_saturation_visible() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Poll, "time-poll", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let item = |timestamp_ms, id: &str| TimedEvent {
        timestamp_ms,
        event: dm(id, "room", id),
    };
    let checkpoint = ingress
        .open_time_checkpoint("timed-inbox".into(), 100, 15)
        .await
        .unwrap();
    let first = ingress
        .submit_timed(
            "timed-inbox".into(),
            checkpoint,
            vec![item(110, "first"), item(99, "historical")],
            TimeCoverage::Complete { through_ms: 110 },
        )
        .await
        .unwrap();
    assert_eq!(first.receipts[0].disposition, Disposition::Historical);
    assert_eq!(first.checkpoint.boundary_ids, ["first".to_owned()].into());
    assert_eq!(first.checkpoint.discovery_baseline_ms, 100);
    let send = driver.sent().await;
    assert_eq!(reply(&send.attempt), "answer first");
    status(&gateway, |state| {
        delivery(state, &send.attempt.delivery_id, 0).is_some_and(|row| row["part_state"] == "sent")
    })
    .await;
    gateway.shutdown().await.unwrap();

    let driver = Driver::new(Transport::Poll, "time-poll", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let old = ingress
        .open_time_checkpoint("timed-inbox".into(), 100, 15)
        .await
        .unwrap();
    assert_eq!(old, first.checkpoint);
    let live = item(110, "live");
    let duplicate = item(110, "first");
    driver.push(live.event.clone()).await;
    assert_eq!(reply(&driver.sent().await.attempt), "answer live");
    let saturated = ingress
        .submit_timed(
            "timed-inbox".into(),
            old.clone(),
            vec![live.clone(), duplicate.clone()],
            TimeCoverage::Saturated,
        )
        .await
        .unwrap();
    assert!(saturated.gap);
    assert_eq!(saturated.checkpoint, old);
    assert!(saturated.receipts.iter().all(|receipt| receipt.repeated));
    let merged = ingress
        .submit_timed(
            "timed-inbox".into(),
            old,
            vec![live, duplicate, item(110, "another")],
            TimeCoverage::Complete { through_ms: 110 },
        )
        .await
        .unwrap();
    assert_eq!(
        merged.checkpoint.boundary_ids,
        ["another".to_owned(), "first".to_owned(), "live".to_owned()].into()
    );
    assert_eq!(merged.receipts.iter().filter(|r| !r.repeated).count(), 1);
    assert_eq!(reply(&driver.sent().await.attempt), "answer another");
    assert_eq!(model.requests().len(), 3);
    assert_eq!(
        gateway.messaging_status().await.unwrap()["connections"][0]["gap"],
        true
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn shared_conversation_keeps_destinations_and_command_outcomes_scoped() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "shared-destinations", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let first = dm("first", "one", "first");
    let second = dm("second", "two", "second");
    let anchor = ingress
        .verify_destination(first.room.clone(), expires())
        .await
        .unwrap();
    let member = ingress
        .verify_destination(second.room.clone(), expires())
        .await
        .unwrap();
    gateway
        .bind_messaging_conversation(&member, &anchor)
        .await
        .unwrap();
    let set_model = InboundEvent {
        body: InboundBody::Command(Command::SelectModel {
            model: "second-model".into(),
        }),
        ..dm("change-model", "two", "")
    };
    driver.push(set_model.clone()).await;
    applied(&gateway, "change-model", "command_complete").await;
    assert_eq!(
        ingress
            .invocation_outcome(set_model.id, set_model.room, set_model.sender)
            .await
            .unwrap(),
        Some(InvocationOutcome::Applied)
    );
    driver.push(first).await;
    driver.push(second).await;
    assert_eq!(driver.sent().await.attempt.payload.room.chat, "one");
    assert_eq!(driver.sent().await.attempt.payload.room.chat, "two");
    let final_state = status(&gateway, |s| {
        input(s, "second").is_some_and(|row| row["state"] == "done")
    })
    .await;
    let first = input(&final_state, "first").unwrap();
    let second = input(&final_state, "second").unwrap();
    assert_eq!(first["session"], second["session"]);
    assert!(first["session"].is_string());
    assert_ne!(first["route"], second["route"]);
    assert_eq!(model.requests()[0]["model"], "fixture");
    assert_eq!(model.requests()[1]["model"], "second-model");
    let id = gateway
        .send_messaging_notification(&member, "manual-1", "notice".into())
        .unwrap();
    assert_eq!(
        id,
        gateway
            .send_messaging_notification(&member, "manual-1", "notice".into())
            .unwrap()
    );
    assert!(
        gateway
            .send_messaging_notification(&member, "manual-1", "changed".into())
            .is_err()
    );
    assert_eq!(driver.sent().await.attempt.delivery_id, id);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn deferred_native_result_survives_restart_and_is_claimed_once() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "result-actions", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let original = dm("question", "one", "steer wait");
    driver.push(original.clone()).await;
    wait_for_model(&model, "steer wait").await;
    let action = ingress
        .defer_result(
            original.id.clone(),
            original.room.clone(),
            original.sender.clone(),
            expires(),
        )
        .await
        .unwrap();
    model.release_waiting_turn();
    status(&gateway, |s| {
        input(s, "question").is_some_and(|row| row["state"] == "done")
    })
    .await;
    assert!(driver.sent.try_recv().is_err());
    gateway.shutdown().await.unwrap();

    let driver = Driver::new(Transport::Push, "result-actions", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let fetch = |id, chat| InboundEvent {
        body: InboundBody::Command(Command::FetchResult {
            action: action.id.clone(),
        }),
        ..dm(id, chat, "")
    };
    let wrong = fetch("wrong", "two");
    driver.push(wrong.clone()).await;
    applied(&gateway, "wrong", "command_complete").await;
    assert_eq!(
        ingress
            .invocation_outcome(wrong.id, wrong.room, wrong.sender)
            .await
            .unwrap(),
        Some(InvocationOutcome::Forbidden)
    );
    let correct = fetch("retrieve", "one");
    driver.push(correct.clone()).await;
    applied(&gateway, "retrieve", "command_complete").await;
    let receipt = ingress
        .invocation_outcome(
            correct.id.clone(),
            correct.room.clone(),
            correct.sender.clone(),
        )
        .await
        .unwrap();
    assert!(matches!(
        receipt,
        Some(InvocationOutcome::ResultReady { .. })
    ));
    assert!(driver.push(correct.clone()).await.repeated);
    assert!(
        ingress
            .release_result(
                action.id.clone(),
                correct.id.clone(),
                correct.room.clone(),
                correct.sender.clone()
            )
            .await
            .unwrap()
    );
    let sent = driver.sent().await;
    assert_eq!(
        receipt,
        Some(InvocationOutcome::ResultReady {
            delivery: sent.attempt.delivery_id
        })
    );
    assert!(
        !ingress
            .release_result(action.id, correct.id, correct.room, correct.sender)
            .await
            .unwrap()
    );
    assert_eq!(model.requests().len(), 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn scheduled_topic_confirmation_survives_a_restart_and_late_retry() {
    use mercury_engine::cron::{DeliveryStatus, Draft, RunStatus};

    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "scheduled-topic", true);
    let owner = model.gateway(root.path(), vec![driver.config(policy())]).await;
    driver.ready().await;
    let mut event = dm("setup", "group", "create route");
    event.room.kind = RoomKind::Group;
    event.room.thread = Some("reports".into());
    let room = event.room.clone();
    let route = driver.push(event).await.route.unwrap();
    driver.sent().await.finish(confirmed("setup-receipt"));

    let scheduler = &owner.shared.scheduler;
    // Make a one-shot job due now without waiting a minute or claiming it manually.
    let created = chrono::Utc::now() - chrono::Duration::seconds(61);
    let job = scheduler.create(Draft {
        name: "Topic report".into(),
        prompt: "scheduled report".into(),
        deliver: format!("channel:{route}"),
        schedule: "in 1m".into(),
        ..Draft::default()
    }, created).unwrap();
    owner.shared.scheduler_notify.notify_one();
    let sent = driver.sent().await;
    let run = scheduler.runs(&job.id).unwrap().remove(0);
    let id = store::key("notification", &("cron", &run.id)).unwrap();
    assert_eq!(sent.attempt.delivery_id, id);
    assert_eq!(sent.attempt.payload.room, room);
    assert_eq!(reply(&sent.attempt), "answer scheduled report");
    let attempt = sent.attempt.attempt;
    sent.finish(DeliveryResult::Uncertain);
    status(&owner, |s| delivery(s, &id, 0).is_some_and(|p| p["part_state"] == "uncertain")).await;
    owner.shutdown().await.unwrap();

    let owner = model.gateway(root.path(), vec![driver.config(policy())]).await;
    let resumed = driver.ready().await;
    let pending = UncertainDelivery { delivery_id: id.clone(), part: 0, attempt, room };
    assert_eq!(resumed.uncertain_deliveries().await.unwrap(), [pending.clone()]);
    assert!(resumed.reconcile_delivery(pending.clone(), confirmed("topic-receipt")).await.unwrap());
    status(&owner, |s| delivery(s, &id, 0).is_some_and(|p| p["part_state"] == "sent")).await;
    owner.shutdown().await.unwrap();

    // A delayed negative acknowledgement for the original attempt cannot reopen it.
    let owner = model.gateway(root.path(), vec![driver.config(policy())]).await;
    let current = driver.ready().await;
    let retry = DeliveryResult::Retryable { after: Duration::ZERO, scope: RetryScope::Part };
    assert!(!current.reconcile_delivery(pending, retry).await.unwrap());
    owner.shared.scheduler_notify.notify_one();
    assert!(timeout(Duration::from_millis(250), driver.sent.recv()).await.is_err(),
        "a stale retry sent a confirmed report again");
    assert!(current.uncertain_deliveries().await.unwrap().is_empty());
    let state = owner.messaging_status().await.unwrap();
    let part = delivery(&state, &id, 0).unwrap();
    assert_eq!(part["state"], "sent");
    assert_eq!(part["part_state"], "sent");
    assert_eq!(part["attempt"], attempt);
    assert_eq!(part["route"], route);
    let runs = owner.shared.scheduler.runs(&job.id).unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].id, run.id);
    assert_eq!(runs[0].status, RunStatus::Completed);
    let checkpoint = runs[0].delivery.as_ref().unwrap();
    assert_eq!(checkpoint.status, DeliveryStatus::Queued);
    assert_eq!(checkpoint.intent_id.as_deref(), Some(id.as_str()));
    assert_eq!(checkpoint.route, route);
    owner.shutdown().await.unwrap();
    assert!(driver.sent.try_recv().is_err());
    assert_eq!(model.requests().len(), 2, "one route setup and one scheduled run");
}

#[tokio::test]
async fn wake_only_recovers_new_work_without_a_message_send() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let make = || {
        let mut driver = Driver::new(Transport::Push, "wake-only", false);
        driver.fixture.capabilities = Capabilities {
            wake: true,
            ..Default::default()
        };
        driver
    };
    let driver = make();
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    assert_eq!(
        ingress.wake("first".into()).await.unwrap_err(),
        GatewayError::TemporarilyUnavailable
    );
    gateway
        .set_messaging_wake_target(
            "fixture",
            WakeTarget {
                target: "inbox".into(),
                instructions: "steer wait".into(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        ingress.wake("first".into()).await.unwrap().disposition,
        Disposition::Accepted
    );
    wait_for_model(&model, "steer wait").await;
    assert!(ingress.wake("first".into()).await.unwrap().repeated);
    assert_eq!(
        ingress.wake("second".into()).await.unwrap().disposition,
        Disposition::Accepted
    );
    model.release_waiting_turn();
    model.release_waiting_turn();
    status(&gateway, |s| {
        ["first", "second"]
            .iter()
            .all(|id| input(s, id).is_some_and(|r| r["state"] == "done"))
    })
    .await;
    assert!(driver.sent.try_recv().is_err());
    assert!(
        ingress
            .drain_activity(16)
            .await
            .unwrap()
            .events
            .iter()
            .any(|e| e.status == WakeStatus::Complete)
    );
    gateway.shutdown().await.unwrap();
    let driver = make();
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    assert!(ingress.wake("second".into()).await.unwrap().repeated);
    assert_eq!(model.requests().len(), 2);
    assert!(!ingress.capabilities().text_delivery);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn prompt_decision_is_durable_and_reuse_checks_the_current_route_policy() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let mut policy = policy();
    policy.direct_tools = true;
    policy.scope.direct.turn.approval = Some(ApprovalPolicy::Manual);
    policy.scope.direct.turn.approval_reuse = Some(ApprovalReuse::Persistent);
    let driver = Driver::new(Transport::Push, "approval-reuse", true);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy.clone())])
        .await;
    driver.ready().await;
    driver.push(dm("first", "one", "approval")).await;
    let prompt = driver.sent().await;
    let id = prompt_id(&prompt.attempt).to_owned();
    assert!(matches!(
        prompt.attempt.payload.body,
        DeliveryBody::Prompt {
            prompt: Prompt::Approval {
                allow_session: true,
                allow_persistent: true,
                ..
            },
            ..
        }
    ));
    prompt.finish(confirmed("approval-card"));
    let approve = control(
        "approve",
        "one",
        Control::Respond {
            action_id: id,
            response: Response::ApprovePersistently,
        },
    );
    driver.push(approve.clone()).await;
    applied(&gateway, "approve", "applied").await;
    let first = driver.sent().await;
    let delivery_id = first.attempt.delivery_id.clone();
    first.finish(confirmed("first-reply"));
    status(&gateway, |state| {
        delivery(state, &delivery_id, 0).is_some_and(|row| row["part_state"] == "sent")
    })
    .await;
    gateway.shutdown().await.unwrap();

    let driver = Driver::new(Transport::Push, "approval-reuse", true);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy.clone())])
        .await;
    let ingress = driver.ready().await;
    assert!(driver.push(approve.clone()).await.repeated);
    assert_eq!(
        ingress
            .callback_outcome(
                approve.id.clone(),
                approve.room.clone(),
                approve.sender.clone(),
                expires()
            )
            .await
            .unwrap(),
        Some(InvocationOutcome::Applied)
    );
    assert_eq!(
        ingress
            .callback_outcome(approve.id, approve.room, approve.sender, 1)
            .await
            .unwrap(),
        Some(InvocationOutcome::Expired)
    );
    driver.push(dm("second", "one", "approval")).await;
    let second = driver.sent().await;
    assert!(matches!(
        second.attempt.payload.body,
        DeliveryBody::Reply(_)
    ));
    second.finish(confirmed("second-reply"));
    policy.scope.direct.turn.approval_reuse = Some(ApprovalReuse::Session);
    gateway.set_adapter_policy("fixture", policy).await.unwrap();
    driver.push(dm("third", "one", "approval")).await;
    let prompt = driver.sent().await;
    let id = prompt_id(&prompt.attempt).to_owned();
    assert!(matches!(
        prompt.attempt.payload.body,
        DeliveryBody::Prompt {
            prompt: Prompt::Approval {
                allow_persistent: false,
                ..
            },
            ..
        }
    ));
    prompt.finish(confirmed("next-prompt"));
    driver
        .push(control(
            "too-broad",
            "one",
            Control::Respond {
                action_id: id.clone(),
                response: Response::ApprovePersistently,
            },
        ))
        .await;
    applied(&gateway, "too-broad", "forbidden").await;
    driver
        .push(control(
            "deny",
            "one",
            Control::Respond {
                action_id: id,
                response: Response::Deny,
            },
        ))
        .await;
    applied(&gateway, "deny", "applied").await;
    driver.sent().await.finish(confirmed("third-reply"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_muted_chat_drops_messages_until_mute_is_sent_again_or_it_expires() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "mutes", false);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let mute = |id: &str, change| InboundEvent {
        body: InboundBody::Command(Command::Mute { change }),
        ..dm(id, "chat", "")
    };
    let outcome = |event: InboundEvent| {
        let ingress = ingress.clone();
        async move {
            ingress.invocation_outcome(event.id, event.room, event.sender).await.unwrap()
        }
    };
    let disposition = |event: InboundEvent| {
        let ingress = ingress.clone();
        async move { ingress.submit(vec![event], None).await.unwrap().receipts[0].disposition }
    };

    let on = mute("mute-on", MuteChange::Toggle);
    driver.push(on.clone()).await;
    applied(&gateway, "mute-on", "command_complete").await;
    assert_eq!(outcome(on).await, Some(InvocationOutcome::Muted { until_ms: None }));
    assert_eq!(disposition(dm("quiet", "chat", "hello")).await, Disposition::Muted);
    assert_eq!(disposition(dm("elsewhere", "other", "elsewhere")).await, Disposition::Accepted);
    assert_eq!(reply(&driver.sent().await.attempt), "answer elsewhere");

    let typo = mute("mute-typo", MuteChange::parse("soon"));
    driver.push(typo.clone()).await;
    applied(&gateway, "mute-typo", "command_complete").await;
    assert_eq!(outcome(typo).await, Some(InvocationOutcome::MuteUsage));
    for seconds in [0, u64::MAX] {
        let id = format!("mute-invalid-{seconds}");
        let invalid = mute(&id, MuteChange::For { seconds });
        driver.push(invalid.clone()).await;
        applied(&gateway, &id, "command_complete").await;
        assert_eq!(outcome(invalid).await, Some(InvocationOutcome::MuteUsage));
    }
    assert_eq!(disposition(dm("still-quiet", "chat", "hello")).await, Disposition::Muted);

    let off = mute("mute-off", MuteChange::Toggle);
    driver.push(off.clone()).await;
    applied(&gateway, "mute-off", "command_complete").await;
    assert_eq!(outcome(off).await, Some(InvocationOutcome::Unmuted));
    assert_eq!(disposition(dm("heard", "chat", "back")).await, Disposition::Accepted);
    assert_eq!(reply(&driver.sent().await.attempt), "answer back");

    let timed = mute("mute-timed", MuteChange::For { seconds: 1 });
    driver.push(timed.clone()).await;
    applied(&gateway, "mute-timed", "command_complete").await;
    assert!(matches!(outcome(timed).await, Some(InvocationOutcome::Muted { until_ms: Some(_) })));
    assert_eq!(disposition(dm("timed-quiet", "chat", "hello")).await, Disposition::Muted);
    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    assert_eq!(disposition(dm("expired", "chat", "later")).await, Disposition::Accepted);
    assert_eq!(reply(&driver.sent().await.attempt), "answer later");
    gateway.shutdown().await.unwrap();
}

// The model's approval request: `get_current_time({})` fenced takes 28 units.
const CARD_COMMAND: &str = "get_current_time({})";
const CARD_WHOLE: usize = 28;

fn approval_policy() -> AccessPolicy {
    let mut policy = policy();
    policy.direct_tools = true;
    policy.scope.direct.turn.approval = Some(ApprovalPolicy::Manual);
    policy.scope.direct.turn.approval_reuse = Some(ApprovalReuse::Persistent);
    policy
}

async fn start_card_turn(
    model: &Model, root: &Path, account: &str, limit: usize,
) -> (Driver, RunningGateway) {
    let mut driver = Driver::new(Transport::Push, account, true);
    driver.fixture.capabilities.prompt_text.limit = limit;
    let gateway = model.gateway(root, vec![driver.config(approval_policy())]).await;
    driver.ready().await;
    driver.push(dm("first", "one", "approval")).await;
    (driver, gateway)
}

fn approval_card(attempt: &SendAttempt) -> (&str, bool, bool, bool) {
    let DeliveryBody::Prompt {
        prompt: Prompt::Approval { text, allow_session, allow_persistent, deny_only },
        ..
    } = &attempt.payload.body
    else {
        panic!("not an approval card")
    };
    (text, *allow_session, *allow_persistent, *deny_only)
}

async fn answer_card(
    driver: &Driver, gateway: &RunningGateway, id: &str, action: &str, response: Response, outcome: &str,
) {
    driver
        .push(control(id, "one", Control::Respond { action_id: action.into(), response }))
        .await;
    applied(gateway, id, outcome).await;
}

#[tokio::test]
async fn a_failed_channel_receipt_write_keeps_the_original_reply_claimed() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "receipt-write", true);
    let gateway = model.gateway(root.path(), vec![driver.config(approval_policy())]).await;
    let ingress = driver.ready().await;
    driver.push(dm("first", "one", "approval")).await;
    let card = driver.sent().await;
    let action = prompt_id(&card.attempt).to_owned();
    let delivery_id = card.attempt.delivery_id.clone();
    let part = card.attempt.part;
    card.finish(confirmed("card"));
    // The forced write failure restarts the adapter. Let it record the card first.
    status(&gateway, |state| {
        delivery(state, &delivery_id, part).is_some_and(|row| row["part_state"] == "sent")
    }).await;
    ingress.store.write(|tx| {
        tx.execute_batch("CREATE TRIGGER reject_reuse BEFORE INSERT ON messaging_tool_approvals
            BEGIN SELECT RAISE(ABORT, 'fixture rejected final write'); END;")?;
        Ok(())
    }).unwrap();
    let response = control("approve", "one", Control::Respond {
        action_id: action, response: Response::ApprovePersistently,
    });
    // The failed write restarts the adapter, which can drop its frame acknowledgement.
    let intake = ingress.submit(vec![response.clone()], None).await.unwrap();
    assert!(!intake.receipts[0].repeated);
    let ingress = driver.ready().await;
    applied(&gateway, "approve", "already_claimed").await;
    assert!(driver.push(response.clone()).await.repeated);
    assert_eq!(ingress.invocation_outcome(response.id, response.room, response.sender).await.unwrap(),
        Some(InvocationOutcome::AlreadyClaimed));
    assert_eq!(ingress.store.read(|db| Ok(db.query_row(
        "SELECT COUNT(*) FROM messaging_tool_approvals", [], |row| row.get::<_, i64>(0),
    )?)).unwrap(), 0);
    driver.sent().await.finish(confirmed("reply"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_late_channel_answer_cannot_turn_an_expiry_into_an_applied_receipt() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    mercury_engine::settings::ProfileSettings::update(
        root.path(), serde_json::json!({"approval_timeout":2}).as_object().unwrap(),
    ).unwrap();
    let driver = Driver::new(Transport::Push, "late-card", true);
    let gateway = model.gateway(root.path(), vec![driver.config(approval_policy())]).await;
    let ingress = driver.ready().await;
    driver.push(dm("first", "one", "approval")).await;
    let card = driver.sent().await;
    let action = prompt_id(&card.attempt).to_owned();
    card.finish(confirmed("card"));
    // A native timeout closes the card with a denial marker. A late denial
    // must not be mistaken for a successful reply just because it matches.
    driver.sent().await.finish(confirmed("reply"));
    answer_card(&driver, &gateway, "late-deny", &action, Response::Deny, "expired").await;
    answer_card(&driver, &gateway, "late-approve", &action, Response::ApprovePersistently, "expired").await;
    let event = dm("late-approve", "one", "");
    assert_eq!(ingress.invocation_outcome(event.id, event.room, event.sender).await.unwrap(),
        Some(InvocationOutcome::Expired));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_command_that_fits_the_card_is_shown_whole_and_approved() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let (driver, gateway) = start_card_turn(&model, root.path(), "approval-whole", CARD_WHOLE).await;
    let card = driver.sent().await;
    let action = prompt_id(&card.attempt).to_owned();
    assert_eq!(approval_card(&card.attempt), (format!("```\n{CARD_COMMAND}\n```").as_str(), true, true, false));
    card.finish(confirmed("card"));
    answer_card(&driver, &gateway, "approve", &action, Response::ApprovePersistently, "applied").await;
    driver.sent().await.finish(confirmed("reply"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_shortened_card_follows_the_whole_command_and_can_then_be_approved() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let (driver, gateway) = start_card_turn(&model, root.path(), "approval-above", CARD_WHOLE - 1).await;
    let command = driver.sent().await;
    assert_eq!(reply(&command.attempt), format!("```\n{CARD_COMMAND}\n```"));
    command.finish(confirmed("command"));
    let card = driver.sent().await;
    let action = prompt_id(&card.attempt).to_owned();
    let (text, allow_session, allow_persistent, deny_only) = approval_card(&card.attempt);
    assert!(text.ends_with("the full command (20 characters) is in the message above."));
    assert_eq!((allow_session, allow_persistent, deny_only), (true, true, false));
    card.finish(confirmed("card"));
    answer_card(&driver, &gateway, "approve", &action, Response::ApproveForSession, "applied").await;
    driver.sent().await.finish(confirmed("reply"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn a_card_whose_command_was_not_delivered_whole_can_only_be_denied() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let (driver, gateway) = start_card_turn(&model, root.path(), "approval-denied", CARD_WHOLE - 1).await;
    let command = driver.sent().await;
    assert!(matches!(command.attempt.payload.body, DeliveryBody::Reply(_)));
    command.finish(DeliveryResult::Rejected);
    let card = driver.sent().await;
    let action = prompt_id(&card.attempt).to_owned();
    let (text, allow_session, allow_persistent, deny_only) = approval_card(&card.attempt);
    assert!(text.ends_with("so only Deny is offered. Review it in the CLI or Desktop app."));
    assert_eq!((allow_session, allow_persistent, deny_only), (false, false, true));
    card.finish(confirmed("card"));
    answer_card(&driver, &gateway, "approve", &action, Response::Approve, "forbidden").await;
    answer_card(&driver, &gateway, "session", &action, Response::ApproveForSession, "forbidden").await;
    answer_card(&driver, &gateway, "deny", &action, Response::Deny, "applied").await;
    driver.sent().await.finish(confirmed("reply"));
    gateway.shutdown().await.unwrap();
}

// Seed the same durable boundary as a process exit after dispatch, before
// the platform acknowledgement. Avoid starting hundreds of model turns.
fn interrupted_backlog(ingress: &Ingress) {
    let connection = ingress.connection_name();
    ingress.store.write(|tx| {
        for index in 0..203 {
            let owner = if index == 100 { "other-account" } else { connection };
            let room = Room {
                chat: format!("chat-{index}"),
                thread: Some(format!("topic-{index}")),
                kind: RoomKind::Direct,
            };
            let route = store::Route::new(owner, room.clone(), None)?;
            routes::insert_route(tx, &route)?;
            let intent = DeliveryIntent {
                id: format!("outbox-{index}"),
                room: room.clone(),
                reply_anchor: None,
                edit_target: None,
                body: DeliveryBody::Reply(Message::text("durable output")),
            };
            store::enqueue(tx, &route, None, &intent)?;
            let part = DeliveryPart {
                room, body: intent.body, edit_target: None, effect: Effect::default(),
            };
            assert!(store::install_plan(tx, owner, &intent.id, &[part])?);
            tx.execute(
                "UPDATE messaging_parts SET stage='sending',generation='disconnected',attempt=3 WHERE delivery=?1",
                [&intent.id],
            )?;
        }
        Ok(())
    }).unwrap();
}

#[tokio::test]
async fn reconciliation_walks_past_a_full_page_without_skipping_when_earlier_receipts_settle() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let driver = Driver::new(Transport::Push, "backlog", true);
    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let original = driver.ready().await;
    gateway.shutdown().await.unwrap();
    interrupted_backlog(&original);

    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let ingress = driver.ready().await;
    let first = ingress.uncertain_page(None).await.unwrap();
    assert_eq!(first.attempts.len(), 200);
    assert_eq!(
        first.attempts,
        ingress.uncertain_deliveries().await.unwrap()
    );
    assert_eq!(first.attempts[0].delivery_id, "outbox-0");
    assert_eq!(first.attempts[199].delivery_id, "outbox-200");
    assert!(
        !first
            .attempts
            .iter()
            .any(|row| row.delivery_id == "outbox-100")
    );
    let cursor = first.next.unwrap();

    for index in [0, 199] {
        let item = first.attempts[index].clone();
        assert_eq!(item.attempt, 3);
        assert_eq!(item.part, 0);
        assert!(
            ingress
                .reconcile_delivery(item, confirmed(&format!("proof-{index}")))
                .await
                .unwrap()
        );
    }
    let last = ingress.uncertain_page(Some(cursor.clone())).await.unwrap();
    assert!(last.next.is_none());
    assert_eq!(last.attempts.len(), 2);
    for (item, index) in last.attempts.iter().zip([201, 202]) {
        assert_eq!(item.delivery_id, format!("outbox-{index}"));
        assert_eq!(item.room.chat, format!("chat-{index}"));
        assert_eq!(item.room.thread, Some(format!("topic-{index}")));
    }
    let current = ingress.uncertain_page(None).await.unwrap();
    assert_eq!(current.attempts.len(), 200);
    assert!(
        current.next.is_none(),
        "an exact page has no extra continuation"
    );
    let mut wrong = last.attempts[0].clone();
    wrong.room.thread = None;
    assert!(
        !ingress
            .reconcile_delivery(wrong, confirmed("wrong-topic"))
            .await
            .unwrap()
    );
    gateway.shutdown().await.unwrap();

    let gateway = model
        .gateway(root.path(), vec![driver.config(policy())])
        .await;
    let resumed = driver.ready().await;
    assert_eq!(
        ingress.uncertain_page(None).await.unwrap_err(),
        GatewayError::StaleConnection
    );
    assert_eq!(
        resumed.uncertain_page(Some(cursor)).await.unwrap_err(),
        GatewayError::StaleConnection
    );
    assert_eq!(
        resumed.uncertain_deliveries().await.unwrap(),
        current.attempts
    );
    let settled = first.attempts[0].clone();
    assert!(
        !resumed
            .store
            .record(
                resumed.connection_name(),
                Some("disconnected"),
                &settled.delivery_id,
                (settled.part, settled.attempt),
                DeliveryResult::Rejected,
                false
            )
            .unwrap()
    );
    assert!(
        !resumed
            .reconcile_delivery(settled, confirmed("repeat"))
            .await
            .unwrap()
    );
    assert!(driver.sent.try_recv().is_err());
    assert!(model.requests().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn polling_and_push_recover_the_same_topic_and_outbox_after_disconnect() {
    for shape in [Transport::Poll, Transport::Push] {
        let root = TempDir::new().unwrap();
        let model = Model::new().await;
        let driver = Driver::new(shape, "shared-contract", true);
        let gateway = model
            .gateway(root.path(), vec![driver.config(policy())])
            .await;
        let original = driver.ready().await;
        let mut event = dm("stable-upstream", "dm", "hello");
        event.room.thread = Some("private-topic".into());
        let room = event.room.clone();
        let mut denied = dm("denied", "dm", "private");
        denied.sender.id = "not-enrolled".into();
        let rejected = driver.push(denied).await;
        assert_eq!(rejected.disposition, Disposition::Forbidden);
        assert!(rejected.route.is_none());
        let checkpoint = matches!(shape, Transport::Poll).then(|| advance(None, "committed"));
        let result = driver.frame(vec![event.clone()], checkpoint).await.unwrap();
        let accepted = &result.receipts[0];
        assert_eq!(accepted.disposition, Disposition::Accepted);
        let sent = driver.sent().await;
        assert_eq!(sent.attempt.payload.room, room);
        assert_eq!(
            sent.attempt.reply_anchor.as_deref(),
            Some("stable-upstream")
        );
        let id = sent.attempt.delivery_id.clone();
        drop(sent);
        let before = status(&gateway, |s| {
            delivery(s, &id, 0).is_some_and(|p| p["part_state"] == "uncertain")
        })
        .await;
        let session = &input(&before, "stable-upstream").unwrap()["session"];
        assert!(session.is_string());
        gateway.shutdown().await.unwrap();

        // Leave the plugin off for one owner lifetime. The outbox must not
        // discard ambiguity or send when no account has been verified.
        let offline = model.gateway(root.path(), Vec::new()).await;
        assert!(driver.sent.try_recv().is_err());
        assert_eq!(
            original.uncertain_deliveries().await.unwrap_err(),
            GatewayError::StaleConnection
        );
        offline.shutdown().await.unwrap();
        let other_id =
            deliver_on_second_account(&model, root.path(), shape, &event, accepted, &id, session)
                .await;

        let gateway = model
            .gateway(root.path(), vec![driver.config(policy())])
            .await;
        let resumed = driver.ready().await;
        assert_eq!(resumed.connection_name(), original.connection_name());
        let checkpoint = resumed.checkpoint("inbox".into()).await.unwrap();
        assert_eq!(
            checkpoint.as_deref(),
            matches!(shape, Transport::Poll).then_some("committed")
        );
        let duplicate = driver.push(event.clone()).await;
        assert!(duplicate.repeated);
        assert_eq!(duplicate.route, accepted.route);
        event.room.thread = Some("other-topic".into());
        assert_eq!(driver.push(event).await.disposition, Disposition::Conflict);
        let [attempt]: [UncertainDelivery; 1] = resumed
            .uncertain_deliveries()
            .await
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(attempt.room, room);
        assert_eq!(attempt.delivery_id, id);
        assert_eq!(
            resumed
                .reconcile_delivery(attempt.clone(), DeliveryResult::Uncertain)
                .await
                .unwrap_err(),
            GatewayError::Invalid
        );
        assert!(
            resumed
                .reconcile_delivery(attempt.clone(), confirmed("accepted-on-platform"))
                .await
                .unwrap()
        );
        let settled = status(&gateway, |s| {
            delivery(s, &id, 0).is_some_and(|p| p["part_state"] == "sent")
        })
        .await;
        let original_input = routed_input(&settled, accepted);
        assert_eq!(original_input["session"], *session);
        assert_eq!(original_input["conflict"], true);
        assert_eq!(delivery(&settled, &other_id, 0).unwrap()["part_state"], "sent");
        assert!(resumed.uncertain_deliveries().await.unwrap().is_empty());
        assert!(driver.sent.try_recv().is_err());
        assert_eq!(model.requests().len(), 2);
        gateway.shutdown().await.unwrap();
    }
}

fn routed_input<'a>(state: &'a Value, receipt: &IntakeReceipt) -> &'a Value {
    let route = receipt.route.as_deref().unwrap();
    state["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"] == receipt.id && row["route"] == route)
        .unwrap()
}

async fn deliver_on_second_account(
    model: &Model,
    root: &Path,
    shape: Transport,
    event: &InboundEvent,
    first: &IntakeReceipt,
    first_id: &str,
    first_session: &Value,
) -> String {
    // With the first adapter disabled, an independent account can receive
    // the same event id in the same topic without inheriting its outbox.
    let other = Driver::new(shape, "independent", true);
    let mut config = other.config(policy());
    config.name = "other".into();
    let gateway = model.gateway(root, vec![config]).await;
    let live = other.ready().await;
    assert!(live.uncertain_deliveries().await.unwrap().is_empty());
    let second = other.push(event.clone()).await;
    assert_eq!(second.disposition, Disposition::Accepted);
    assert!(!second.repeated);
    assert_ne!(second.route, first.route);
    let reply = other.sent().await;
    assert_eq!(reply.attempt.payload.room, event.room);
    let other_id = reply.attempt.delivery_id.clone();
    assert_ne!(other_id, first_id);
    reply.finish(confirmed("other-receipt"));
    let active = status(&gateway, |s| {
        delivery(s, &other_id, 0).is_some_and(|p| p["part_state"] == "sent")
    })
    .await;
    let other_input = routed_input(&active, &second);
    assert!(other_input["session"].is_string());
    assert_ne!(other_input["session"], *first_session);
    assert!(other.push(event.clone()).await.repeated);
    assert!(other.sent.try_recv().is_err());
    gateway.shutdown().await.unwrap();
    other_id
}
