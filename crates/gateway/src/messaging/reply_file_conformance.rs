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
