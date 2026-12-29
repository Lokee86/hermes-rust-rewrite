use super::*;

async fn fixture(
    root: &Path,
    model: &Model,
    tools: bool,
    attachments: bool,
) -> (RunningGateway, Driver, Ingress, std::path::PathBuf) {
    let mut push = Driver::new(Transport::Push, "reply-files", true);
    push.fixture.capabilities.attachments = attachments;
    let mut access = policy();
    access.direct_tools = tools;
    let gateway = model.gateway(root, vec![push.config(access)]).await;
    let ingress = push.ready().await;
    push.push(dm("start", "files", "hello")).await;
    push.sent().await.finish(confirmed("hello"));
    let state = status(&gateway, |s| {
        input(s, "start").is_some_and(|row| row["stage"] == "done" || row["state"] == "done")
    })
    .await;
    let session = input(&state, "start").unwrap()["session"].as_str().unwrap();
    let workspace = gateway
        .shared
        .library
        .session(session)
        .unwrap()
        .directory
        .join("workspace");
    fs::create_dir_all(&workspace).unwrap();
    (gateway, push, ingress, workspace)
}

async fn respond(model: &Model, push: &Driver, text: &str) -> Sent {
    model.set_waiting_reply(text);
    model.release_waiting_turn();
    assert_eq!(
        push.push(dm("request", "files", "steer wait"))
            .await
            .disposition,
        Disposition::Accepted
    );
    push.sent().await
}

fn stored(ingress: &Ingress) -> Vec<Vec<u8>> {
    ingress
        .store
        .read(|tx| {
            let mut stmt = tx.prepare("SELECT bytes FROM messaging_media WHERE connection=?1")?;
            Ok(stmt
                .query_map([&ingress.connection], |row| row.get(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?)
        })
        .unwrap()
}

fn message(sent: &Sent) -> &Message {
    let DeliveryBody::Reply(message) = &sent.attempt.payload.body else {
        panic!("expected a reply")
    };
    message
}

#[tokio::test]
async fn outbound_policy_stages_only_approved_bytes_and_retries_the_same_snapshot() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let (gateway, push, ingress, workspace) = fixture(root.path(), &model, true, true).await;
    fs::create_dir(workspace.join("generated")).unwrap();
    for (path, data) in [
        (".env.local", "protected fixture"),
        (".gitignore", "draft*.txt"),
        (".hermesignore", "private/"),
        ("draft-1.txt", "ignored fixture"),
        ("wrong.png", "unsupported file"),
        ("artifact.bin", "unknown format"),
        ("notes.md", "password=harmless-sample"),
        ("generated/table.csv", "time,total\n1,25"),
    ] {
        fs::write(workspace.join(path), data).unwrap();
    }
    let sent = respond(&model,&push,"Here is the table.\nMEDIA:.env.local\nMEDIA:draft-1.txt\nMEDIA:wrong.png\nMEDIA:artifact.bin\nMEDIA:notes.md\nMEDIA:generated/table.csv\nEnd of report.").await;
    assert_eq!(
        message(&sent).text,
        "Here is the table.\nEnd of report.\nOne or more reply files could not be sent."
    );
    assert_eq!(message(&sent).attachments.len(), 1);
    let file = message(&sent).attachments[0].clone();
    assert_eq!(file.name(), "table.csv");
    let approved = b"time,total\n1,25";
    assert_eq!(
        ingress.reply_artifact(&sent.attempt, &file).await.unwrap(),
        approved
    );
    assert_eq!(stored(&ingress), [approved.to_vec()]);
    let delivery = sent.attempt.delivery_id.clone();
    let outbox: String = ingress
        .store
        .read(|tx| {
            Ok(tx.query_row(
                "SELECT intent FROM messaging_deliveries WHERE id=?1",
                [&delivery],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    assert!(outbox.contains("table.csv"));
    for private in [
        ".env.local",
        "draft-1.txt",
        "wrong.png",
        "artifact.bin",
        "notes.md",
        "generated/",
        "harmless-sample",
        "MEDIA:",
        "protected fixture",
        "ignored fixture",
        "unsupported file",
        "unknown format",
    ] {
        assert!(!outbox.contains(private));
    }
    fs::write(workspace.join("generated/table.csv"), b"changed").unwrap();
    fs::write(workspace.join(".hermesignore"), "*.csv").unwrap();
    sent.finish(DeliveryResult::Retryable {
        after: Duration::from_millis(50),
        scope: RetryScope::Destination,
    });
    let retry = push.sent().await;
    assert_eq!(retry.attempt.delivery_id, delivery);
    assert_eq!(retry.attempt.attempt, 2);
    assert_eq!(message(&retry).attachments, [file.clone()]);
    assert_eq!(
        ingress.reply_artifact(&retry.attempt, &file).await.unwrap(),
        approved
    );
    assert_eq!(stored(&ingress), [approved.to_vec()]);
    retry.finish(confirmed("file-accepted"));
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn generated_speech_from_the_originating_turn_is_delivered_only_when_allowed() {
    const WAV: &[u8] = b"RIFF\x24\0\0\0WAVEfmt ";
    for (tools, attachments, expected) in [(true, true, 1), (false, true, 0), (true, false, 0)] {
        let root = TempDir::new().unwrap();
        mercury_engine::settings::ProfileSettings::update(
            root.path(),
            json!({"approval_mode": "off", "speech_model": "tts-fixture"}).as_object().unwrap(),
        )
        .unwrap();
        let model = Model::new().await;
        let (gateway, push, ingress, _workspace) = fixture(root.path(), &model, tools, attachments).await;
        assert_eq!(push.push(dm("speak", "files", "speak")).await.disposition, Disposition::Accepted);
        let sent = push.sent().await;
        assert_eq!(message(&sent).text, "spoken audio ready");
        assert_eq!(message(&sent).attachments.len(), expected);
        if expected == 1 {
            let file = message(&sent).attachments[0].clone();
            assert_eq!(file.name(), "tool-result.wav");
            assert_eq!(ingress.reply_artifact(&sent.attempt, &file).await.unwrap(), WAV);
            assert_eq!(stored(&ingress), [WAV.to_vec()]);
            let outbox: String = ingress
                .store
                .read(|tx| {
                    Ok(tx.query_row(
                        "SELECT intent FROM messaging_deliveries WHERE id=?1",
                        [&sent.attempt.delivery_id],
                        |row| row.get(0),
                    )?)
                })
                .unwrap();
            assert!(outbox.contains("tool-result.wav"), "{outbox}");
        } else {
            assert!(stored(&ingress).is_empty());
        }
        sent.finish(confirmed("speech"));
        gateway.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn approved_thread_file_survives_an_uncertain_send_and_a_proven_retry() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let mut access = policy();
    access.direct_tools = true;
    access.scope.direct.turn.approval = Some(ApprovalPolicy::Manual);
    let driver = Driver::new(Transport::Push, "file-recovery", true);
    let gateway = model
        .gateway(root.path(), vec![driver.config(access.clone())])
        .await;
    let ingress = driver.ready().await;
    let mut request = dm("write", "files", "write artifact");
    request.room.thread = Some("reports".into());
    let accepted = driver.push(request.clone()).await;
    assert_eq!(accepted.disposition, Disposition::Accepted);
    let prompt = driver.sent().await;
    assert_eq!(prompt.attempt.payload.room, request.room);
    let mut approve = control(
        "allow",
        "files",
        Control::Respond {
            action_id: prompt_id(&prompt.attempt).to_owned(),
            response: Response::Approve,
        },
    );
    approve.room = request.room.clone();
    let card = prompt.attempt.delivery_id.clone();
    prompt.finish(confirmed("approval-card"));
    let decision = driver.push(approve.clone()).await;
    applied(&gateway, "allow", "applied").await;
    let sent = driver.sent().await;
    let original = sent.attempt.clone();
    assert_eq!(original.payload.room, request.room);
    assert_eq!(original.reply_anchor, request.reply_anchor);
    let [file] = message(&sent).attachments.as_slice() else {
        panic!("expected one file")
    };
    assert_eq!(file.name(), "result.txt");
    let bytes = ingress.reply_artifact(&original, file).await.unwrap();
    assert_eq!(bytes, b"scoped artifact");
    drop(sent); // Lost acknowledgement. A fresh connection has no proof of non-delivery yet.
    let id = &original.delivery_id;
    let state = status(&gateway, |s| {
        delivery(s, id, 0).is_some_and(|p| p["part_state"] == "uncertain")
    })
    .await;
    let session = input(&state, "write").unwrap()["session"].as_str().unwrap();
    let path = gateway
        .shared
        .library
        .session(session)
        .unwrap()
        .directory
        .join("workspace/result.txt");
    assert_eq!(fs::read(&path).unwrap(), bytes);
    gateway.shutdown().await.unwrap();
    fs::write(&path, b"local revision").unwrap();

    let driver = Driver::new(Transport::Push, "file-recovery", true);
    let gateway = model
        .gateway(root.path(), vec![driver.config(access.clone())])
        .await;
    let resumed = driver.ready().await;
    let duplicate = driver.push(request.clone()).await;
    assert!(duplicate.repeated);
    assert_eq!(duplicate.route, accepted.route);
    assert!(driver.push(approve.clone()).await.repeated);
    let [pending]: [UncertainDelivery; 1] = resumed
        .uncertain_deliveries()
        .await
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(pending.delivery_id, *id);
    assert_eq!(pending.room, request.room);
    assert_eq!((pending.part, pending.attempt), (0, 1));
    assert!(driver.sent.try_recv().is_err());

    // The platform has now confirmed the original attempt was never accepted.
    let rejected = DeliveryResult::Retryable {
        after: Duration::from_millis(1),
        scope: RetryScope::Part,
    };
    assert!(
        resumed
            .reconcile_delivery(pending.clone(), rejected.clone())
            .await
            .unwrap()
    );
    let retry = driver.sent().await;
    assert_eq!(
        retry.attempt,
        SendAttempt {
            attempt: 2,
            ..original
        }
    );
    let file = &message(&retry).attachments[0];
    assert_eq!(
        resumed.reply_artifact(&retry.attempt, file).await.unwrap(),
        bytes
    );
    retry.finish(confirmed("file-delivered"));
    let settled = status(&gateway, |s| {
        delivery(s, &pending.delivery_id, 0).is_some_and(|p| p["part_state"] == "sent")
    })
    .await;
    let receipt = delivery(&settled, &pending.delivery_id, 0).unwrap();
    assert_eq!(receipt["route"], accepted.route.as_deref().unwrap());
    assert_eq!(receipt["attempt"], 2);
    assert_eq!(delivery(&settled, &card, 0).unwrap()["part_state"], "sent");
    assert_eq!(settled["deliveries"].as_array().unwrap().len(), 2);
    gateway.shutdown().await.unwrap();

    let gateway = model
        .gateway(root.path(), vec![driver.config(access)])
        .await;
    let reopened = driver.ready().await;
    assert!(
        !reopened
            .reconcile_delivery(pending.clone(), rejected)
            .await
            .unwrap()
    );
    assert_eq!(
        driver.push(request).await,
        IntakeReceipt {
            repeated: true,
            ..accepted
        }
    );
    assert_eq!(
        driver.push(approve).await,
        IntakeReceipt {
            repeated: true,
            ..decision
        }
    );
    let after = gateway.messaging_status().await.unwrap();
    assert_eq!(after["deliveries"], settled["deliveries"]);
    assert_eq!(input(&after, "write").unwrap()["session"], session);
    assert_eq!(input(&after, "allow").unwrap()["reason"], "applied");
    assert!(reopened.uncertain_deliveries().await.unwrap().is_empty());
    assert_eq!(model.requests().len(), 2);
    assert_eq!(fs::read(path).unwrap(), b"local revision");
    assert!(driver.sent.try_recv().is_err());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn outbound_file_limit_and_the_connection_capability_still_apply() {
    for (tools, attachments, expected) in [(false, true, 0), (true, false, 0), (true, true, 8)] {
        let root = TempDir::new().unwrap();
        let model = Model::new().await;
        let (gateway, push, ingress, workspace) =
            fixture(root.path(), &model, tools, attachments).await;
        let mut answer = String::new();
        for i in 0..9 {
            fs::write(
                workspace.join(format!("report-{i}.txt")),
                format!("output {i}"),
            )
            .unwrap();
            answer.push_str(&format!("MEDIA:report-{i}.txt\n"));
        }
        let sent = respond(&model, &push, &answer).await;
        assert_eq!(
            message(&sent).text,
            "One or more reply files could not be sent."
        );
        assert_eq!(message(&sent).attachments.len(), expected);
        assert_eq!(stored(&ingress).len(), expected);
        sent.finish(confirmed("refused"));
        gateway.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn only_the_reincluded_csv_reaches_storage_outbox_and_delivery() {
    for wildcard in ["*", "**"] {
        let root = TempDir::new().unwrap();
        let model = Model::new().await;
        let (gateway, push, ingress, workspace) = fixture(root.path(), &model, true, true).await;
        for dir in ["reports", "shared"] {
            fs::create_dir(workspace.join(dir)).unwrap();
        }
        fs::write(
            workspace.join(".gitignore"),
            format!("reports/\n!reports/{wildcard}\nshared/{wildcard}\n!shared/summary.csv\n"),
        )
        .unwrap();
        let approved = b"total\n25";
        fs::write(workspace.join("reports/draft.csv"), b"draft\n10").unwrap();
        fs::write(workspace.join("shared/summary.csv"), approved).unwrap();
        fs::write(workspace.join("shared/other.csv"), b"other\n5").unwrap();
        let sent = respond(
            &model,
            &push,
            "MEDIA:reports/draft.csv\nMEDIA:shared/summary.csv\nMEDIA:shared/other.csv",
        )
        .await;
        let files = &message(&sent).attachments;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].name(), "summary.csv");
        assert_eq!(
            ingress
                .reply_artifact(&sent.attempt, &files[0])
                .await
                .unwrap(),
            approved
        );
        assert_eq!(stored(&ingress), [approved.to_vec()]);
        let outbox: String = ingress
            .store
            .read(|tx| {
                Ok(tx.query_row(
                    "SELECT intent FROM messaging_deliveries WHERE id=?1",
                    [&sent.attempt.delivery_id],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        assert!(outbox.contains("summary.csv"));
        assert!(!outbox.contains("draft.csv") && !outbox.contains("other.csv"));
        sent.finish(confirmed("summary"));
        gateway.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn one_reply_file_named_twice_reaches_the_channel_once() {
    let root = TempDir::new().unwrap();
    let model = Model::new().await;
    let (gateway, push, ingress, workspace) = fixture(root.path(), &model, true, true).await;
    let file = workspace.join("draft.txt");
    fs::write(&file, "one copy").unwrap();
    let absolute = workspace.canonicalize().unwrap().join("draft.txt");
    let response = format!(
        "Here is the draft.\nMEDIA:draft.txt\nMEDIA:draft.txt\nMEDIA:{}",
        absolute.display()
    );
    let sent = respond(&model, &push, &response).await;
    assert_eq!(message(&sent).text, "Here is the draft.");
    assert_eq!(
        message(&sent).attachments.len(),
        1,
        "one file, one attachment: {:?}",
        message(&sent).attachments
    );
    assert_eq!(message(&sent).attachments[0].name(), "draft.txt");
    assert_eq!(stored(&ingress), [b"one copy".to_vec()]);
    sent.finish(confirmed("file-accepted"));
    gateway.shutdown().await.unwrap();
}
