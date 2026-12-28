//! Reviewed catalog integrations replayed through the native owner. A push
//! adapter reconnects against the same profile; a repeated event keeps one
//! committed result and the original destination.
use super::*;

#[tokio::test]
async fn feishu_chat_and_card_action_replay_keep_one_native_result_at_the_original_chat() {
    let root = TempDir::new().unwrap();
    mercury_engine::settings::ProfileSettings::update(
        root.path(),
        json!({"approval_mode":"manual"}).as_object().unwrap(),
    )
    .unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "feishu-card", false);
    let mut access = policy();
    access.direct_tools = true;
    let gateway = model
        .gateway(root.path(), vec![push.config(access.clone())])
        .await;
    push.ready().await;

    let chat = dm("feishu-chat-1", "oc_group", "hello");
    assert_eq!(push.push(chat.clone()).await.route.is_some(), true);
    let first = push.sent().await;
    assert_eq!(first.attempt.payload.room, chat.room);
    assert_eq!(first.attempt.reply_anchor.as_deref(), Some(chat.id.as_str()));
    assert_eq!(reply(&first.attempt), "answer hello");
    status(&gateway, |s| {
        input(s, &chat.id).is_some_and(|row| row["state"] == "done")
    })
    .await;

    push.push(dm("feishu-approve", "oc_group", "approval")).await;
    let card = push.sent().await;
    assert_eq!(card.attempt.payload.room, chat.room);
    assert!(matches!(
        card.attempt.payload.body,
        DeliveryBody::Prompt {
            prompt: Prompt::Approval { .. },
            ..
        }
    ));
    let action = prompt_id(&card.attempt).to_owned();
    let answer = control(
        "feishu-card-action-1",
        "oc_group",
        Control::Respond {
            action_id: action.clone(),
            response: Response::Approve,
        },
    );
    push.push(answer.clone()).await;
    let decided = push.sent().await;
    assert_eq!(decided.attempt.payload.room, chat.room);
    assert!(reply(&decided.attempt).starts_with("answer "));
    applied(&gateway, &answer.id, "applied").await;
    let before = status(&gateway, |s| {
        input(s, "feishu-approve").is_some_and(|row| row["state"] == "done")
    })
    .await;
    let session = input(&before, &chat.id).unwrap()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        input(&before, "feishu-approve").unwrap()["session"],
        session.as_str()
    );
    let turns = model.requests().len();
    let deliveries = before["deliveries"].as_array().unwrap().len();
    gateway.shutdown().await.unwrap();

    // The reconnected adapter starts fresh; only the profile store carries the result.
    let resumed = Driver::new(Transport::Push, "feishu-card", false);
    let gateway = model
        .gateway(root.path(), vec![resumed.config(access)])
        .await;
    let ingress = resumed.ready().await;
    assert!(resumed.push(chat.clone()).await.repeated);
    assert!(resumed.push(answer.clone()).await.repeated);
    assert!(resumed.sent.try_recv().is_err());
    assert_eq!(model.requests().len(), turns);
    let state = gateway.messaging_status().await.unwrap();
    assert_eq!(state["deliveries"].as_array().unwrap().len(), deliveries);
    assert_eq!(input(&state, &chat.id).unwrap()["state"], "done");
    assert_eq!(input(&state, &chat.id).unwrap()["session"], session.as_str());
    assert_eq!(input(&state, "feishu-approve").unwrap()["state"], "done");
    assert_eq!(input(&state, &answer.id).unwrap()["reason"], "applied");

    // A new card after reconnect still reaches the original chat and session.
    let next = control(
        "feishu-card-action-2",
        "oc_group",
        Control::Respond {
            action_id: action,
            response: Response::Approve,
        },
    );
    resumed.push(next.clone()).await;
    applied(&gateway, &next.id, "stale").await;
    assert!(resumed.sent.try_recv().is_err());
    let followup = dm("feishu-chat-2", "oc_group", "after reconnect");
    resumed.push(followup.clone()).await;
    let sent = resumed.sent().await;
    assert_eq!(sent.attempt.payload.room, chat.room);
    assert_eq!(
        sent.attempt.reply_anchor.as_deref(),
        Some(followup.id.as_str())
    );
    assert_eq!(reply(&sent.attempt), "answer after reconnect");
    let state = status(&gateway, |s| {
        input(s, &followup.id).is_some_and(|row| row["state"] == "done")
    })
    .await;
    assert_eq!(
        input(&state, &followup.id).unwrap()["session"],
        session.as_str()
    );
    assert_eq!(model.requests().len(), turns + 1);

    gateway.enable_adapter("fixture", false).await.unwrap();
    assert_eq!(
        ingress
            .submit(vec![dm("feishu-chat-3", "oc_group", "disabled")], None)
            .await
            .unwrap_err(),
        GatewayError::StaleConnection
    );
    assert_eq!(model.requests().len(), turns + 1);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn qq_bot_conversation_replay_after_reconnect_keeps_one_turn_receipt_and_target() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let push = Driver::new(Transport::Push, "qqbot-account", false);
    let gateway = model
        .gateway(root.path(), vec![push.config(policy())])
        .await;
    push.ready().await;

    let first = dm("qq-event-1", "c2c-openid", "hello");
    let receipt = push.push(first.clone()).await;
    assert_eq!(receipt.disposition, Disposition::Accepted);
    assert!(receipt.route.is_some() && !receipt.repeated);
    let sent = push.sent().await;
    assert_eq!(sent.attempt.payload.room, first.room);
    assert_eq!(sent.attempt.reply_anchor.as_deref(), Some(first.id.as_str()));
    assert_eq!(reply(&sent.attempt), "answer hello");
    let receipt_id = sent.attempt.delivery_id.clone();
    let before = status(&gateway, |s| {
        input(s, "qq-event-1").is_some_and(|row| row["state"] == "done")
            && delivery(s, &receipt_id, 0)
                .is_some_and(|row| row["state"] == "sent" && row["attempt"] == 1)
    })
    .await;
    let session = input(&before, "qq-event-1").unwrap()["session"]
        .as_str()
        .unwrap()
        .to_owned();
    let route = receipt.route.clone().unwrap();
    let deliveries = before["deliveries"].as_array().unwrap().len();
    gateway.shutdown().await.unwrap();

    let resumed = Driver::new(Transport::Push, "qqbot-account", false);
    let gateway = model
        .gateway(root.path(), vec![resumed.config(policy())])
        .await;
    let ingress = resumed.ready().await;
    let repeat = resumed.push(first.clone()).await;
    assert!(repeat.repeated);
    assert_eq!(repeat.disposition, Disposition::Accepted);
    assert_eq!(repeat.route.as_deref(), Some(route.as_str()));
    assert!(resumed.sent.try_recv().is_err());
    assert_eq!(model.requests().len(), 1);
    let state = gateway.messaging_status().await.unwrap();
    assert_eq!(state["deliveries"].as_array().unwrap().len(), deliveries);
    assert_eq!(input(&state, "qq-event-1").unwrap()["state"], "done");
    assert_eq!(
        input(&state, "qq-event-1").unwrap()["session"],
        session.as_str()
    );

    // Same text with a fresh provider event is a new authorized turn at the same target.
    let second = dm("qq-event-2", "c2c-openid", "hello");
    resumed.push(second.clone()).await;
    let reply2 = resumed.sent().await;
    assert_eq!(reply2.attempt.payload.room, first.room);
    assert_eq!(
        reply2.attempt.reply_anchor.as_deref(),
        Some(second.id.as_str())
    );
    assert_eq!(reply(&reply2.attempt), "answer hello");
    let state = status(&gateway, |s| {
        input(s, "qq-event-2").is_some_and(|row| row["state"] == "done")
    })
    .await;
    assert_eq!(
        input(&state, "qq-event-2").unwrap()["session"],
        session.as_str()
    );
    assert_eq!(model.requests().len(), 2);

    gateway.enable_adapter("fixture", false).await.unwrap();
    assert_eq!(
        ingress
            .submit(vec![dm("qq-event-3", "c2c-openid", "disabled")], None)
            .await
            .unwrap_err(),
        GatewayError::StaleConnection
    );
    gateway.shutdown().await.unwrap();
}
