use super::*;
use std::time::Duration;

fn mono_wav(samples: usize) -> Vec<u8> {
    let data_len = (samples * 2) as u32;
    let mut wav = Vec::with_capacity(44 + samples * 2);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&16_000u32.to_le_bytes());
    wav.extend_from_slice(&32_000u32.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.resize(44 + samples * 2, 0);
    wav
}

struct StubAudio;

impl AudioService for StubAudio {
    fn transcribe<'a>(
        &'a self,
        _profile: &'a Path,
        _wav: &'a [u8],
    ) -> mercury_gateway_core::messaging::AdapterFuture<'a, Result<String, GatewayError>> {
        Box::pin(async { Ok("transcribed voice note".to_owned()) })
    }
}

#[tokio::test]
async fn restart_resumes_deferred_transfers_and_repairs_full_history_pages() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model
        .gateway_with_audio(root.path(), vec![], Some(Arc::new(StubAudio)))
        .await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-resume", settings).await;

    // A deferred voice transfer stays pending across the restart.
    let wav = mono_wav(320);
    std::fs::write(exchange.path().join("voice.wav"), &wav).unwrap();
    let wav_len = wav.len() as i64;
    fixture.emit_item(direct_item(
        1,
        30,
        "",
        Some(file_info(50, "voice.wav", wav_len, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.receives().contains(&50) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    fixture.push_descr_ready(direct_item(
        1,
        30,
        "",
        Some(file_info(50, "voice.wav", wav_len, "rcvInvitation", None)),
        None,
    ));
    wait_status(&gateway, |status| {
        status["verification"]["simplex-resume"]["pending_transfers"] == 1
    })
    .await;
    fixture.update_history(direct_item(
        1,
        30,
        "",
        Some(file_info(
            50,
            "voice.wav",
            wav_len,
            "rcvComplete",
            Some("voice.wav"),
        )),
        None,
    ));
    gateway.shutdown().await.unwrap();

    let resumed = model
        .gateway_with_audio(root.path(), vec![], Some(Arc::new(StubAudio)))
        .await;
    // Resume finds the completed item and finishes the voice transcription.
    let done = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if model
                .requests()
                .iter()
                .any(|request| has_content(request, "transcribed voice note"))
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    if done.is_err() {
        let db = mercury_engine::db::open_current_read_only(root.path())
            .unwrap()
            .unwrap();
        let rows: Vec<(String, String)> = db
            .prepare("SELECT state, COALESCE(last_error,'') FROM messaging_simplex_transfers")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        let status = resumed.messaging_status().await.unwrap();
        panic!(
            "no transcript: transfers={rows:?} commands={:?} status={status}",
            fixture.commands()
        );
    }
    wait_status(&resumed, |status| {
        status["verification"]["simplex-resume"]["ready"] == true
            && status["verification"]["simplex-resume"]["pending_transfers"] == 0
    })
    .await;

    // Repairs paginate past a full page of unseen history.
    for id in 100..=154 {
        fixture.add_history(direct_item(1, id, &format!("backlog {id}"), None, None));
    }
    fixture.close_socket();
    wait_status(&resumed, |status| {
        status["verification"]["simplex-resume"]["ready"] == true
            && status["input"].as_array().is_some_and(|rows| {
                rows.iter().any(|row| {
                    row["id"]
                        .as_str()
                        .is_some_and(|id| id.ends_with("-d-1-154"))
                        && row["state"] == "done"
                })
            })
    })
    .await;
    let settled = wait_status(&resumed, |status| status["connections"][0]["gap"] == false).await;
    assert!(
        settled["verification"]["simplex-resume"]["recovered"]
            .as_i64()
            .is_some_and(|count| count > 0),
        "repaired items count as recovered: {settled}"
    );
    let commands = fixture.commands();
    assert!(
        commands.iter().any(|command| command.contains("after=30")),
        "repair resumes from the persisted anchor: {commands:?}"
    );
    // The persisted anchor means the last-one baseline runs once per room at
    // most; a lost read would re-issue it for every repaired item.
    assert_eq!(
        commands
            .iter()
            .filter(|command| command.contains("count=1"))
            .count(),
        1,
        "{commands:?}"
    );
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn changed_binding_credentials_fail_closed() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-bind", settings).await;
    wait_status(&gateway, |status| {
        status["verification"]["simplex-bind"]["ready"] == true
    })
    .await;

    // The daemon answers the next handshake as a different user.
    fixture.set_user(active_user(7, 700, 800, 900));
    fixture.close_socket();
    let status = wait_status(&gateway, |status| {
        status["connections"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["health"] == "credentials"))
    })
    .await;
    assert_eq!(status["connections"][0]["health"], "credentials");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_clears_group_membership_until_rejoin() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1", "member-7"], &["5"]);
    enroll(&gateway, &fixture, "simplex-rejoin", settings).await;

    // Group 5 is joined through an event only; the daemon directory lacks it.
    fixture.push_group_event("userJoinedGroup", 5, "extra");
    fixture.emit_item(group_item(5, "member-7", 20, "hello", false, None, None));
    wait_sends(&fixture, 1).await;
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    // Reconnect resets joined state; a group item before a fresh join is
    // refused at delivery, so no /_send is attempted for it.
    wait_status(&resumed, |status| {
        status["verification"]["simplex-rejoin"]["ready"] == true
    })
    .await;
    fixture.emit_item(group_item(
        5,
        "member-7",
        21,
        "still out",
        false,
        None,
        None,
    ));
    wait_status(&resumed, |status| {
        find_input(status, "-g-5-21").is_some_and(|row| row["state"] == "done")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        fixture.sends().len(),
        1,
        "membership reset refuses group items"
    );
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_resume_preserves_the_mention_flag() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1", "member-7"], &["2"]);
    settings["access"]["rooms"]["2"]["mention_required"] = json!(true);
    enroll(&gateway, &fixture, "simplex-mresume", settings).await;

    std::fs::write(exchange.path().join("note.txt"), "note body").unwrap();
    fixture.push_group_event("userJoinedGroup", 2, "team");
    let offered = || {
        group_item(
            2,
            "member-7",
            30,
            "",
            true,
            Some(file_info(60, "note.txt", 9, "rcvInvitation", None)),
            None,
        )
    };
    fixture.emit_item(offered());
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.receives().contains(&60) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    fixture.push_descr_ready(offered());
    wait_status(&gateway, |status| {
        status["verification"]["simplex-mresume"]["pending_transfers"] == 1
    })
    .await;
    fixture.update_history(group_item(
        2,
        "member-7",
        30,
        "",
        true,
        Some(file_info(
            60,
            "note.txt",
            9,
            "rcvComplete",
            Some("note.txt"),
        )),
        None,
    ));
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    // The resumed event keeps mentioned=true, so the mention-required room admits it.
    wait_sends(&fixture, 1).await;
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_repairs_from_the_persisted_item_anchor() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-anchor", settings).await;

    fixture.emit_item(direct_item(1, 25, "hello", None, None));
    fixture.emit_item(direct_item(1, 26, "world", None, None));
    wait_sends(&fixture, 2).await;
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    wait_status(&resumed, |status| {
        status["verification"]["simplex-anchor"]["ready"] == true
    })
    .await;
    wait_status(&resumed, |status| status["connections"][0]["gap"] == false).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let commands = fixture.commands();
    // The last delivered item's anchor drives the repair fetch.
    assert!(
        commands.iter().any(|command| command.contains("after=26")),
        "repair resumes from the persisted item anchor: {commands:?}"
    );
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let state: String = db
        .query_row(
            "SELECT state FROM messaging_simplex_events WHERE item_id=26",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "done");
    drop(db);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn restart_reconciles_completed_and_dead_transfers() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-rfix", settings).await;

    std::fs::write(exchange.path().join("done.bin"), vec![b'd'; 8]).unwrap();
    for (item_id, file_id, name) in [
        (30_i64, 50_i64, "done.bin"),
        (31, 51, "dead.bin"),
        (32, 52, "wait.bin"),
    ] {
        fixture.emit_item(direct_item(
            1,
            item_id,
            "",
            Some(file_info(file_id, name, 8, "rcvInvitation", None)),
            None,
        ));
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while !(fixture.receives().contains(&50)
            && fixture.receives().contains(&51)
            && fixture.receives().contains(&52))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    wait_status(&gateway, |status| {
        status["verification"]["simplex-rfix"]["pending_transfers"] == 3
    })
    .await;

    // Remote truth at restart: one file landed, the other died.
    fixture.update_history(direct_item(
        1,
        30,
        "",
        Some(file_info(
            50,
            "done.bin",
            8,
            "rcvComplete",
            Some("done.bin"),
        )),
        None,
    ));
    fixture.update_history(direct_item(
        1,
        31,
        "",
        Some(file_info(51, "dead.bin", 8, "rcvError", None)),
        None,
    ));
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    let settled = wait_status(&resumed, |status| {
        status["verification"]["simplex-rfix"]["ready"] == true
            && status["verification"]["simplex-rfix"]["pending_transfers"] == 1
    })
    .await;
    assert_eq!(
        settled["verification"]["simplex-rfix"]["recovered"], 1,
        "only the completed transfer counts: {settled}"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let receives_52 = fixture.receives().iter().filter(|id| **id == 52).count();
    assert_eq!(
        receives_52,
        1,
        "an already-requested transfer is not re-requested on resume: {:?}",
        fixture.receives()
    );
    let failed = wait_status(&resumed, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"].as_str().is_some_and(|id| id.ends_with("-d-1-31")))
        })
    })
    .await;
    let dead = failed["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["id"].as_str().is_some_and(|id| id.ends_with("-d-1-31")))
        .cloned()
        .unwrap();
    assert!(
        dead["state"] == "failed" || dead["state"] == "refused" || dead["state"] == "done",
        "dead transfer resolved, not stuck deferred: {dead}"
    );
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn rejected_files_without_captions_do_not_count_as_recovered() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-rrej", settings).await;

    fixture.emit_item(direct_item(1, 20, "seed", None, None));
    wait_sends(&fixture, 1).await;
    gateway.shutdown().await.unwrap();

    // The daemon reports a dead file that was never seen before the restart;
    // refusing it is not recovered work because nothing was deliverable.
    fixture.add_history(direct_item(
        1,
        30,
        "",
        Some(file_info(60, "dead.bin", 4, "rcvError", None)),
        None,
    ));
    let resumed = model.gateway(root.path(), vec![]).await;
    let settled = wait_status(&resumed, |status| {
        status["verification"]["simplex-rrej"]["ready"] == true
    })
    .await;
    assert_eq!(settled["verification"]["simplex-rrej"]["recovered"], 0);
    resumed.shutdown().await.unwrap();
}
