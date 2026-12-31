use super::*;

#[tokio::test]
async fn removed_dm_and_group_grants_refuse_delivery_before_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, None, &["1", "member-7"], &["2"]);
    enroll(&gateway, &fixture, "simplex-policy", settings).await;

    fixture.emit_item(group_item(
        2,
        "member-7",
        60,
        "steer wait",
        false,
        None,
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while model.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    set_policy(
        &gateway,
        "simplex-policy",
        policy_value(&["1", "member-7"], &[]),
    )
    .await;
    model.release_waiting_turn();
    wait_status(&gateway, |status| {
        find_input(status, "-g-2-60").is_some_and(|row| row["state"] == "done")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        fixture.sends().is_empty(),
        "removed group grant must refuse delivery"
    );

    set_policy(&gateway, "simplex-policy", policy_value(&["1"], &[])).await;
    fixture.emit_item(direct_item(1, 61, "steer wait", None, None));
    tokio::time::timeout(Duration::from_secs(10), async {
        while model.requests().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    set_policy(&gateway, "simplex-policy", policy_value(&[], &[])).await;
    model.release_waiting_turn();
    wait_status(&gateway, |status| {
        find_input(status, "-d-1-61").is_some_and(|row| row["state"] == "done")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        fixture.sends().is_empty(),
        "removed DM grant must refuse delivery"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn contact_and_group_events_update_membership_verification_and_gaps() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(
        &fixture,
        None,
        &["1", "9", "member-7", "member-8", "member-9"],
        &["2"],
    );
    enroll(&gateway, &fixture, "simplex-events", settings).await;

    // The connect sweep verifies destinations for every admitted contact/group.
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let verified: i64 = db
        .query_row(
            "SELECT count(*) FROM messaging_verified_destinations",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(verified, 2);
    drop(db);

    // A contact request with a non-positive id is ignored entirely.
    let user = fixture.service.lock().unwrap().user.clone();
    fixture.push_raw(json!({
        "type": "contactRequest",
        "user": user,
        "contactRequest": {"contactRequestId": 0}
    }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let request_events: i64 = db
        .query_row(
            "SELECT count(*) FROM messaging_simplex_events WHERE event_id LIKE '%-cr-%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(request_events, 0);
    drop(db);

    // A foreign-user contact event reports a gap instead of mutating state.
    fixture.push_contact_event(
        "contactConnected",
        Some(active_user(2, 999, 888, 777)),
        9,
        "mallory",
    );
    wait_status(&gateway, |status| status["connections"][0]["gap"] == true).await;

    // A contact event for an admitted contact records membership and verifies
    // its destination for evidence-free delivery.
    fixture.push_contact_event("contactConnected", None, 9, "mallory");
    let expected_room = serde_json::to_string(&Room {
        kind: RoomKind::Direct,
        chat: "9".to_owned(),
        thread: None,
    })
    .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let db = mercury_engine::db::open_current_read_only(root.path())
                .unwrap()
                .unwrap();
            let rows: i64 = db
                .query_row(
                    "SELECT count(*) FROM messaging_verified_destinations d
                     JOIN messaging_routes r ON r.id = d.route WHERE r.room = ?1",
                    [&expected_room],
                    |row| row.get(0),
                )
                .unwrap();
            drop(db);
            if rows == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("contact event verifies the admitted contact");

    // Group membership events gate delivery: delete then rejoin.
    fixture.emit_item(group_item(2, "member-7", 20, "before", false, None, None));
    wait_sends(&fixture, 1).await;
    fixture.push_group_event("deletedMemberUser", 2, "team");
    tokio::time::sleep(Duration::from_millis(300)).await;
    fixture.emit_item(group_item(
        2,
        "member-7",
        21,
        "while out",
        false,
        None,
        None,
    ));
    wait_status(&gateway, |status| {
        find_input(status, "-g-2-21").is_some_and(|row| row["state"] == "done")
    })
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(fixture.sends().len(), 1, "unjoined groups refuse delivery");

    fixture.push_group_event("userJoinedGroup", 2, "team");
    tokio::time::sleep(Duration::from_millis(300)).await;
    fixture.emit_item(group_item(2, "member-7", 22, "back in", false, None, None));
    wait_sends(&fixture, 2).await;
    assert_eq!(
        fixture.sends()[1].messages[0]["msgContent"]["text"],
        "answer back in"
    );

    // A group quote names its member author, which must survive hydration.
    fixture.emit_item(group_item(
        2,
        "member-8",
        23,
        "group quote",
        false,
        None,
        Some(json!({
            "itemId": 20,
            "chatDir": {"type": "groupRcv", "groupMember": {"memberId": "member-9"}},
            "content": {"type": "text", "text": "before"}
        })),
    ));
    wait_sends(&fixture, 3).await;
    assert_eq!(fixture.sends()[2].messages[0]["quotedItemId"], 23);
    let request = model.requests().last().cloned().unwrap();
    assert!(has_content(&request, "before"), "{request}");
    // An admitted member author verifies the quote context.
    assert!(!has_content(&request, "\"unverified\":true"), "{request}");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn file_completion_bounds_offers_stages_zero_sizes_and_cleans_up() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    settings["max_file_bytes"] = json!(16);
    settings["access"]["scope"] = json!({"direct": {"turn": {"approval": "off"}}});
    enroll(&gateway, &fixture, "simplex-bounds", settings).await;

    // A daemon error on a room's first read reports a gap instead of being
    // mistaken for a successful baseline.
    fixture.set_inaccessible("d:1", true);
    fixture.emit_item(direct_item(1, 39, "unreadable room", None, None));
    wait_status(&gateway, |status| status["connections"][0]["gap"] == true).await;
    fixture.set_inaccessible("d:1", false);
    fixture.close_socket();
    wait_status(&gateway, |status| {
        status["verification"]["simplex-bounds"]["ready"] == true
            && status["input"]
                .as_array()
                .is_some_and(|rows| rows.iter().all(|row| row["state"] == "done"))
    })
    .await;

    // Offers that fail validation never reach the receive pipeline.
    fixture.emit_item(direct_item(
        1,
        40,
        "bad offer",
        Some(file_info(
            60,
            "oversize.bin",
            i64::MAX / 2,
            "rcvInvitation",
            None,
        )),
        None,
    ));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(fixture.receives().is_empty());
    wait_status(&gateway, |status| {
        status["verification"]["simplex-bounds"]["last_transfer_error"] == "transfer_forbidden"
    })
    .await;
    // The refused-offer event itself is still accepted by the model, so no
    // event may be marked refused.
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let refused: i64 = db
        .query_row(
            "SELECT count(*) FROM messaging_simplex_events WHERE state='refused'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(refused, 0);
    drop(db);

    // A completed file whose declared size is zero still stages: the declared
    // size is advisory, the exchange file is authoritative.
    std::fs::write(exchange.path().join("actual.txt"), "real bytes").unwrap();
    fixture.emit_item(direct_item(
        1,
        41,
        "declared zero",
        Some(file_info(
            61,
            "actual.txt",
            0,
            "rcvComplete",
            Some("actual.txt"),
        )),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !model
            .requests()
            .iter()
            .any(|request| has_content(request, "real bytes"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("declared-zero completed file stages");
    wait_status(&gateway, |status| {
        find_input(status, "-d-1-41").is_some_and(|row| row["state"] == "done")
    })
    .await;

    // Two outbound artifact sends exercise exchange-directory reuse; each
    // daemon completion event removes its staged file.
    let file_sends = |fixture: &Fixture| -> usize {
        fixture
            .sends()
            .iter()
            .filter(|send| send.messages[0].get("fileSource").is_some())
            .count()
    };
    for (n, item_id) in [42, 43].into_iter().enumerate() {
        fixture.emit_item(direct_item(1, item_id, "write artifact", None, None));
        tokio::time::timeout(Duration::from_secs(20), async {
            while file_sends(&fixture) <= n {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("each artifact reply carries its staged file");
    }
    let staged: Vec<String> = fixture
        .sends()
        .iter()
        .filter(|send| send.messages[0].get("fileSource").is_some())
        .map(|send| {
            send.messages[0]["fileSource"]["filePath"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(staged.len(), 2);
    for path in &staged {
        assert!(std::path::Path::new(path).exists(), "{path}");
    }
    let ids = fixture.sent_file_item_ids("@1");
    assert_eq!(ids.len(), 2, "{ids:?}");
    for id in &ids {
        fixture.push_sent_file_event("@1", *id, "sndFileCompleteXFTP");
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while staged
            .iter()
            .any(|path| std::path::Path::new(path).exists())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("sent-file completion removes staged files");

    // A deferred transfer whose exchange file sits exactly at the size limit
    // completes; one byte over would be rejected.
    std::fs::write(exchange.path().join("edge.bin"), vec![b'x'; 16]).unwrap();
    fixture.emit_item(direct_item(
        1,
        44,
        "edge",
        Some(file_info(62, "edge.bin", 16, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.receives().contains(&62) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // Progress events move the transfer to receiving; a foreign completion
    // (wrong item id) does not touch it, and a name mismatch fails it.
    let user = fixture.service.lock().unwrap().user.clone();
    fixture.push_raw(json!({
        "type": "rcvFileStart",
        "user": user,
        "chatItem": direct_item(
            1,
            44,
            "edge",
            Some(file_info(62, "edge.bin", 16, "rcvAccepted", None)),
            None,
        )
    }));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let state: String = db
        .query_row(
            "SELECT state FROM messaging_simplex_transfers WHERE file_id=62",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "receiving");
    drop(db);
    fixture.push_file_error(
        direct_item(
            1,
            45,
            "wrong item",
            Some(file_info(62, "edge.bin", 16, "rcvError", None)),
            None,
        ),
        "rcvFileError",
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let state: String = db
        .query_row(
            "SELECT state FROM messaging_simplex_transfers WHERE file_id=62",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "receiving", "a mismatched file error is ignored");
    drop(db);
    fixture.complete_file_event(direct_item(
        1,
        44,
        "edge",
        Some(file_info(
            62,
            "edge.bin",
            16,
            "rcvComplete",
            Some("edge.bin"),
        )),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !model
            .requests()
            .iter()
            .any(|request| has_content(request, "edge.bin"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("boundary-size transfer completes");
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let transfer_states: Vec<String> = db
        .prepare("SELECT state FROM messaging_simplex_transfers")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(
        transfer_states.contains(&"completed".to_owned()),
        "{transfer_states:?}"
    );
    drop(db);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn oversized_frames_still_reach_the_model() {
    // Text beyond a couple KiB must survive the daemon frame limit.
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-one", settings).await;

    let big = "b".repeat(64 * 1024);
    fixture.emit_item(direct_item(1, 10, &big, None, None));
    tokio::time::timeout(Duration::from_secs(20), async {
        while model.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the oversized inbound frame is delivered");
    wait_sends(&fixture, 1).await;
}

#[tokio::test]
async fn invalid_offers_are_refused_without_receive_requests() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    settings["max_file_bytes"] = json!(16);
    enroll(&gateway, &fixture, "simplex-offers", settings).await;

    // Each offer has exactly one invalid attribute.
    let mut proto_bad = file_info(63, "note.txt", 4, "rcvInvitation", None);
    proto_bad["fileProtocol"] = json!("ftp");
    let offers = [
        file_info(60, "zero.bin", 0, "rcvInvitation", None), // size 0
        file_info(61, "big.bin", 17, "rcvInvitation", None), // over the 16 byte cap
        file_info(62, "a/b.txt", 4, "rcvInvitation", None),  // name with a separator
        proto_bad,                                           // non-xftp protocol
    ];
    for (n, file) in offers.into_iter().enumerate() {
        fixture.emit_item(direct_item(1, 70 + n as i64, "", Some(file), None));
    }
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        !fixture.receives().iter().any(|id| (60..=63).contains(id)),
        "receives={:?}",
        fixture.receives()
    );

    // Without files_folder even a well-formed offer is refused.
    gateway.shutdown().await.unwrap();
    let root2 = tempfile::tempdir().unwrap();
    let gateway2 = model.gateway(root2.path(), vec![]).await;
    let settings = settings_for(&fixture, None, &["1"], &[]);
    enroll(&gateway2, &fixture, "simplex-offers", settings).await;
    fixture.emit_item(direct_item(
        1,
        80,
        "",
        Some(file_info(64, "ok.txt", 4, "rcvInvitation", None)),
        None,
    ));
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(
        !fixture.receives().contains(&64),
        "receives={:?}",
        fixture.receives()
    );
    gateway2.shutdown().await.unwrap();
}

#[tokio::test]
async fn immediate_files_enforce_bounds_and_mark_refusals() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    settings["max_file_bytes"] = json!(16);
    enroll(&gateway, &fixture, "simplex-imm", settings).await;

    let edge = exchange.path().join("edge.bin");
    std::fs::write(&edge, vec![b'e'; 16]).unwrap();
    let over = exchange.path().join("over.bin");
    std::fs::write(&over, vec![b'o'; 20]).unwrap();
    let edge = edge.to_str().unwrap().to_owned();
    let over = over.to_str().unwrap().to_owned();

    // Exact-boundary immediate file is accepted.
    fixture.emit_item(direct_item(
        1,
        10,
        "",
        Some(file_info(61, "edge.bin", 16, "rcvComplete", Some(&edge))),
        None,
    ));
    // Over-limit immediate file is rejected.
    fixture.emit_item(direct_item(
        1,
        11,
        "",
        Some(file_info(62, "over.bin", 20, "rcvComplete", Some(&over))),
        None,
    ));
    // Declared/actual size mismatch is rejected.
    fixture.emit_item(direct_item(
        1,
        12,
        "",
        Some(file_info(63, "edge.bin", 5, "rcvComplete", Some(&edge))),
        None,
    ));
    // Traversal name is rejected.
    fixture.emit_item(direct_item(
        1,
        13,
        "",
        Some(file_info(64, "a/b.txt", 4, "rcvComplete", Some(&edge))),
        None,
    ));

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let status = wait_status(&gateway, |status| {
                status["verification"]["simplex-imm"]["last_transfer_error"]
                    == "attachment_rejected"
            })
            .await;
            let _ = status;
            if model
                .requests()
                .iter()
                .any(|request| has_content(request, "edge.bin"))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("boundary file delivered and rejects recorded");
    tokio::time::sleep(Duration::from_millis(400)).await;

    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    // Rejected empty-caption items continue and land refused.
    for item_id in [11_i64, 12, 13] {
        let state: String = db
            .query_row(
                "SELECT state FROM messaging_simplex_events WHERE event_id LIKE '%-d-1-' || ?1",
                [item_id],
                |row| row.get(0),
            )
            .unwrap_or_else(|_| "missing".to_owned());
        assert_eq!(state, "refused", "item {item_id}");
    }
    drop(db);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn refused_rejection_keeps_transfer_reason() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    settings["max_file_bytes"] = json!(16);
    enroll(&gateway, &fixture, "simplex-imm2", settings).await;
    let ac = direct_item(
        2,
        20,
        "cap",
        Some(file_info(70, "a/b.txt", 4, "rcvInvitation", None)),
        None,
    );
    fixture.emit_item(ac.clone());
    tokio::time::sleep(Duration::from_millis(500)).await;
    fixture.emit_item(ac);
    tokio::time::sleep(Duration::from_millis(800)).await;
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let rows: Vec<(String, Option<String>)> = db
        .prepare(
            "SELECT state, last_error FROM messaging_simplex_events WHERE event_id LIKE '%-d-2-20'",
        )
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    drop(db);
    gateway.shutdown().await.unwrap();
    assert!(
        rows.iter()
            .any(|(state, error)| state == "refused"
                && error.as_deref() == Some("transfer_forbidden")),
        "{rows:?}"
    );
}

#[tokio::test]
async fn deferred_completions_and_failures_mark_states() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    settings["max_file_bytes"] = json!(16);
    enroll(&gateway, &fixture, "simplex-defer", settings).await;

    std::fs::write(exchange.path().join("ok.bin"), vec![b'k'; 16]).unwrap();
    std::fs::write(exchange.path().join("over.bin"), vec![b'v'; 20]).unwrap();

    fixture.emit_item(direct_item(
        1,
        30,
        "",
        Some(file_info(70, "ok.bin", 16, "rcvInvitation", None)),
        None,
    ));
    fixture.emit_item(direct_item(
        1,
        31,
        "",
        Some(file_info(71, "over.bin", 16, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(15), async {
        while fixture.receives().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("both offers request receive");

    // Valid deferred completion lands "completed".
    fixture.complete_file_event(direct_item(
        1,
        30,
        "",
        Some(file_info(70, "ok.bin", 16, "rcvComplete", Some("ok.bin"))),
        None,
    ));
    // An oversized actual file fails the deferred completion.
    fixture.complete_file_event(direct_item(
        1,
        31,
        "",
        Some(file_info(
            71,
            "over.bin",
            16,
            "rcvComplete",
            Some("over.bin"),
        )),
        None,
    ));

    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let done = mercury_engine::db::open_current_read_only(root.path())
                .ok()
                .flatten()
                .map(|db| {
                    let states: Vec<String> = db
                        .prepare("SELECT state FROM messaging_simplex_transfers ORDER BY file_id")
                        .unwrap()
                        .query_map([], |row| row.get(0))
                        .unwrap()
                        .collect::<Result<_, _>>()
                        .unwrap();
                    let refused: bool = db
                        .query_row(
                            "SELECT state='refused' AND last_error='attachment_rejected'
                             FROM messaging_simplex_events WHERE item_id=31",
                            [],
                            |row| row.get(0),
                        )
                        .unwrap_or(false);
                    states == ["completed", "failed"] && refused
                })
                .unwrap_or(false);
            if done {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("transfer states settle");

    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let states: Vec<(i64, String)> = db
        .prepare("SELECT file_id, state FROM messaging_simplex_transfers ORDER BY file_id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        states,
        [(70, "completed".to_owned()), (71, "failed".to_owned())]
    );
    // The errored transfer's event is marked done once the failure is delivered.
    // The completed transfer's event is done; the failed one keeps its reason.
    let event_rows: Vec<(i64, String, Option<String>)> = db
        .prepare("SELECT item_id, state, last_error FROM messaging_simplex_events ORDER BY item_id")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(
        event_rows,
        [
            (30, "done".to_owned(), None),
            (
                31,
                "refused".to_owned(),
                Some("attachment_rejected".to_owned())
            )
        ],
        "{event_rows:?}"
    );
    drop(db);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn transient_send_errors_retry_and_artifact_bounds_apply() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    settings["access"]["scope"] = json!({"direct": {"turn": {"approval": "off"}}});
    enroll(&gateway, &fixture, "simplex-transient", settings).await;

    fixture.fail_next_send("temporarilyFailed");
    fixture.emit_item(direct_item(1, 10, "transient", None, None));
    // The failed send is retried: two attempts reach the daemon.
    tokio::time::timeout(Duration::from_secs(15), async {
        while fixture.sends().len() < 2 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("transient failure is retried");
    let sends = fixture.sends();
    assert_eq!(sends[0].chat_ref, "@1");
    assert_eq!(sends[1].chat_ref, "@1");
    assert_eq!(
        sends[1].messages[0]["msgContent"]["text"],
        "answer transient"
    );
    gateway.shutdown().await.unwrap();

    // An artifact exactly at the limit still sends.
    let root2 = tempfile::tempdir().unwrap();
    let exchange2 = tempfile::tempdir().unwrap();
    let fixture2 = Fixture::start().await;
    let model2 = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway2 = model2.gateway(root2.path(), vec![]).await;
    let mut settings2 = settings_for(&fixture2, Some(exchange2.path()), &["1"], &[]);
    settings2["access"]["scope"] = json!({"direct": {"turn": {"approval": "off"}}});
    settings2["max_file_bytes"] = json!(15);
    enroll(&gateway2, &fixture2, "simplex-edge", settings2).await;
    fixture2.emit_item(direct_item(1, 10, "write artifact", None, None));
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if fixture2.sends().iter().any(|send| {
                send.messages
                    .iter()
                    .any(|message| message.get("fileSource").is_some())
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("boundary-size artifact is delivered");
    gateway2.shutdown().await.unwrap();

    // One byte over the limit: the artifact is not published.
    let root3 = tempfile::tempdir().unwrap();
    let exchange3 = tempfile::tempdir().unwrap();
    let fixture3 = Fixture::start().await;
    let model3 = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway3 = model3.gateway(root3.path(), vec![]).await;
    let mut settings3 = settings_for(&fixture3, Some(exchange3.path()), &["1"], &[]);
    settings3["access"]["scope"] = json!({"direct": {"turn": {"approval": "off"}}});
    settings3["max_file_bytes"] = json!(14);
    enroll(&gateway3, &fixture3, "simplex-over", settings3).await;
    fixture3.emit_item(direct_item(1, 10, "write artifact", None, None));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !fixture3.sends().iter().any(|send| {
            send.messages
                .iter()
                .any(|message| message.get("fileSource").is_some())
        }),
        "sends={:?}",
        fixture3.sends()
    );
    gateway3.shutdown().await.unwrap();
}

#[tokio::test]
async fn foreign_user_frames_are_gapped_and_ignored() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-foreign", settings).await;

    // A frame for a different user is never processed.
    fixture.push_raw(json!({
        "type": "newChatItems",
        "user": {"userId": 999, "userContactId": 999, "agentUserId": 999,
            "profile": {"profileId": 999}},
        "chatItems": [direct_item(1, 10, "foreign", None, None)]
    }));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(model.requests().is_empty(), "{:?}", model.requests());
    assert!(fixture.receives().is_empty());
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn terminal_and_prohibited_files_never_request_receive() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-term", settings).await;

    for (item_id, file_id, name, status, prohibited) in [
        (10_i64, 80_i64, "a.txt", "rcvError", false),
        (11, 81, "b.txt", "rcvCancelled", false),
        (12, 82, "c.txt", "rcvAborted", false),
        (13, 83, "d.txt", "rcvInvitation", true),
    ] {
        let mut file = file_info(file_id, name, 4, status, None);
        if prohibited {
            file["fileProhibited"] = json!(true);
        }
        fixture.emit_item(direct_item(1, item_id, "", Some(file), None));
    }
    tokio::time::sleep(Duration::from_millis(800)).await;
    for file_id in [80_i64, 81, 82, 83] {
        assert!(
            !fixture.receives().contains(&file_id),
            "file {file_id} was received: {:?}",
            fixture.receives()
        );
    }
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn descr_ready_redelivers_and_completion_guards_hold() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    settings["max_file_bytes"] = json!(16);
    enroll(&gateway, &fixture, "simplex-descr", settings).await;

    std::fs::write(exchange.path().join("now.bin"), vec![b'n'; 8]).unwrap();
    // A descr-ready frame carrying a finished file is processed like any item.
    fixture.push_descr_ready(direct_item(
        1,
        40,
        "instant",
        Some(file_info(85, "now.bin", 8, "rcvComplete", Some("now.bin"))),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(15), async {
        while !model
            .requests()
            .iter()
            .any(|request| has_content(request, "now.bin"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("descr-ready item is delivered");

    // A deferred transfer ignores a completion for a different item id.
    fixture.emit_item(direct_item(
        1,
        41,
        "",
        Some(file_info(86, "good.bin", 4, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(15), async {
        while !fixture.receives().contains(&86) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("offer requests receive");
    std::fs::write(exchange.path().join("good.bin"), vec![b'g'; 4]).unwrap();
    fixture.complete_file_event(direct_item(
        1,
        99,
        "",
        Some(file_info(
            86,
            "good.bin",
            4,
            "rcvComplete",
            Some("good.bin"),
        )),
        None,
    ));
    tokio::time::sleep(Duration::from_millis(500)).await;
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let state: String = db
        .query_row(
            "SELECT state FROM messaging_simplex_transfers WHERE file_id=86",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "requested", "mismatched item id must not complete");
    drop(db);

    // A completion naming a different file fails the transfer.
    fixture.complete_file_event(direct_item(
        1,
        41,
        "",
        Some(file_info(
            86,
            "renamed.bin",
            4,
            "rcvComplete",
            Some("good.bin"),
        )),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let state = mercury_engine::db::open_current_read_only(root.path())
                .unwrap()
                .map(|db| {
                    db.query_row(
                        "SELECT state FROM messaging_simplex_transfers WHERE file_id=86",
                        [],
                        |row| row.get::<_, String>(0),
                    )
                    .unwrap()
                })
                .unwrap_or_default();
            if state == "failed" {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("name mismatch fails the transfer");
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let error: Option<String> = db
        .query_row(
            "SELECT last_error FROM messaging_simplex_transfers WHERE file_id=86",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(error.as_deref(), Some("name_mismatch"));
    drop(db);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn verified_destinations_track_access_and_home() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1", "9"], &["2"]);
    settings["access"]["operators"] = json!([]);
    settings["home"] = json!({"kind": "direct", "chat": "3", "thread": null});
    fixture.add_contact(3, "carol");
    enroll(&gateway, &fixture, "simplex-verified", settings).await;
    wait_status(&gateway, |status| {
        status["verification"]["simplex-verified"]["ready"] == true
    })
    .await;

    let verified = |chat: &str| -> i64 {
        mercury_engine::db::open_current_read_only(root.path())
            .unwrap()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM messaging_verified_destinations v
                 JOIN messaging_routes r ON r.id = v.route
                 WHERE r.room LIKE '%\"chat\":\"' || ?1 || '\"%'",
                [chat],
                |row| row.get(0),
            )
            .unwrap()
    };
    // Users and joined-group rooms verify at startup; so does a present home.
    tokio::time::timeout(Duration::from_secs(10), async {
        while verified("1") == 0 || verified("2") == 0 || verified("3") == 0 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("access destinations and home are verified");

    // A contact event for an authorized user verifies its destination.
    assert_eq!(verified("9"), 0);
    fixture.add_contact(9, "nina");
    fixture.push_contact_event("contactConnected", None, 9, "nina");
    tokio::time::timeout(Duration::from_secs(10), async {
        while verified("9") == 0 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("contact event verifies authorized user");

    // A zero contact id never produces a destination.
    fixture.push_contact_event("contactConnected", None, 0, "zero");
    // A joined event for a group outside access never verifies.
    fixture.push_group_event("userJoinedGroup", 3, "stray");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(verified("0"), 0);
    assert_eq!(verified("3"), 1, "only the direct home, not group 3");
    let stray: i64 = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap()
        .query_row(
            "SELECT count(*) FROM messaging_simplex_chats WHERE chat='0'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(stray, 0, "a zero contact id produces no chat row");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn group_events_record_labels_and_joined_state() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &["2"]);
    enroll(&gateway, &fixture, "simplex-labels", settings).await;

    fixture.push_group_event("userJoinedGroup", 2, "Crew");
    fixture.push_contact_event("contactConnected", None, 5, "erin");
    tokio::time::sleep(Duration::from_millis(600)).await;
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let label: String = db
        .query_row(
            "SELECT label FROM messaging_simplex_chats WHERE kind='g' AND chat='2'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(label, "Crew");
    let joined: i64 = db
        .query_row(
            "SELECT joined FROM messaging_simplex_chats WHERE kind='g' AND chat='2'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(joined, 1);
    let contact_label: String = db
        .query_row(
            "SELECT label FROM messaging_simplex_chats WHERE kind='d' AND chat='5'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(contact_label, "erin");
    drop(db);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn sent_file_warnings_mark_effect_file_state() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    settings["access"]["scope"] = json!({"direct": {"turn": {"approval": "off"}}});
    enroll(&gateway, &fixture, "simplex-warn", settings).await;

    fixture.emit_item(direct_item(1, 10, "write artifact", None, None));
    tokio::time::timeout(Duration::from_secs(20), async {
        while fixture
            .sends()
            .iter()
            .all(|send| send.messages[0].get("fileSource").is_none())
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("artifact send staged");
    let item_ids = fixture.sent_file_item_ids("@1");
    assert_eq!(item_ids.len(), 1, "{item_ids:?}");
    fixture.push_sent_file_event("@1", item_ids[0], "sndFileWarning");
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let state: Option<String> = mercury_engine::db::open_current_read_only(root.path())
                .unwrap()
                .and_then(|db| {
                    db.query_row(
                        "SELECT file_state FROM messaging_simplex_effects WHERE receipt=?1",
                        [item_ids[0].to_string()],
                        |row| row.get(0),
                    )
                    .ok()
                    .flatten()
                });
            if state.is_some() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("warning lands on the effect");
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let state: String = db
        .query_row(
            "SELECT file_state FROM messaging_simplex_effects WHERE receipt=?1",
            [item_ids[0].to_string()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "warning");
    drop(db);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn protected_quotes_hydrate_verified_content() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-pquote", settings).await;

    fixture.emit_item(direct_item(
        1,
        20,
        "quoted item",
        None,
        Some(quote(9, "context text", "directRcv")),
    ));
    tokio::time::timeout(Duration::from_secs(15), async {
        while model.requests().is_empty() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("quoted item delivered");
    let requests = model.requests();
    assert!(
        requests
            .iter()
            .any(|request| has_content(request, "context text")),
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .any(|request| has_content(request, "Quoted message supplied")),
        "{requests:?}"
    );

    // A NUL-bearing quote is dropped instead of hydrated, but the item delivers.
    fixture.emit_item(direct_item(
        1,
        21,
        "nul quote",
        None,
        Some(quote(10, "bad\u{0}context", "directRcv")),
    ));
    wait_sends(&fixture, 2).await;
    let request = model.requests().last().cloned().unwrap();
    assert!(
        has_content(&request, "\\\"text\\\":null") && !has_content(&request, "bad"),
        "{request}"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn resume_rejects_items_from_a_different_sender() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1", "member-7"], &["2"]);
    enroll(&gateway, &fixture, "simplex-mismatch", settings).await;

    fixture.emit_item(group_item(
        2,
        "member-7",
        50,
        "",
        false,
        Some(file_info(90, "g.bin", 4, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(15), async {
        while !fixture.receives().contains(&90) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("group offer requested");
    // History now shows the same item credited to a different member.
    fixture.update_history(group_item(
        2,
        "member-8",
        50,
        "",
        false,
        Some(file_info(90, "g.bin", 4, "rcvComplete", Some("g.bin"))),
        None,
    ));
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let failed = mercury_engine::db::open_current_read_only(root.path())
                .unwrap()
                .map(|db| {
                    db.query_row(
                        "SELECT state FROM messaging_simplex_transfers WHERE file_id=90",
                        [],
                        |row| row.get::<_, String>(0),
                    )
                    .unwrap_or_default()
                        == "failed"
                })
                .unwrap_or(false);
            if failed {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("mismatched history item fails the transfer");
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let error: Option<String> = db
        .query_row(
            "SELECT last_error FROM messaging_simplex_transfers WHERE file_id=90",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(error.as_deref(), Some("item_unproven"));
    drop(db);
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn repair_reports_a_gap_at_the_page_limit() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-pages", settings).await;

    fixture.emit_item(direct_item(1, 10, "seed", None, None));
    wait_sends(&fixture, 1).await;
    // More than four full pages of unseen history.
    for id in 100..=305 {
        fixture.add_history(direct_item(1, id, &format!("backlog {id}"), None, None));
    }
    fixture.close_socket();
    wait_status(&gateway, |status| {
        status["connections"]
            .as_array()
            .is_some_and(|rows| rows.iter().any(|row| row["gap"] == true))
    })
    .await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn deferred_items_ignore_non_complete_paths() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    settings["max_file_bytes"] = json!(16);
    enroll(&gateway, &fixture, "simplex-edge", settings).await;

    std::fs::write(exchange.path().join("g.bin"), vec![b'g'; 4]).unwrap();
    fixture.emit_item(direct_item(
        1,
        50,
        "",
        Some(file_info(95, "g.bin", 4, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(15), async {
        while !fixture.receives().contains(&95) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("offer requested");
    // A re-delivered item that carries a path but no complete status must not
    // complete the transfer.
    fixture.emit_item(direct_item(
        1,
        50,
        "",
        Some(file_info(95, "g.bin", 4, "rcvInvitation", Some("g.bin"))),
        None,
    ));
    tokio::time::sleep(Duration::from_millis(600)).await;
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let state: String = db
        .query_row(
            "SELECT state FROM messaging_simplex_transfers WHERE file_id=95",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "requested");
    drop(db);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn incomplete_files_with_paths_still_take_the_offer_path() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-pathoffer", settings).await;

    std::fs::write(exchange.path().join("pre.bin"), vec![b'x'; 8]).unwrap();
    // A present path does not make an invitation an immediate completion.
    fixture.emit_item(direct_item(
        1,
        30,
        "",
        Some(file_info(
            70,
            "pre.bin",
            8,
            "rcvInvitation",
            Some("pre.bin"),
        )),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.receives().contains(&70) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the offer still requests the file");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn redeferred_complete_items_finish_their_transfer() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-redef", settings).await;

    std::fs::write(exchange.path().join("done.bin"), vec![b'd'; 8]).unwrap();
    fixture.emit_item(direct_item(
        1,
        30,
        "",
        Some(file_info(70, "done.bin", 8, "rcvInvitation", None)),
        None,
    ));
    tokio::time::timeout(Duration::from_secs(10), async {
        while !fixture.receives().contains(&70) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the offer requests the file");

    // The same item redelivered as rcvComplete resumes and finishes the transfer.
    fixture.emit_item(direct_item(
        1,
        30,
        "",
        Some(file_info(
            70,
            "done.bin",
            8,
            "rcvComplete",
            Some("done.bin"),
        )),
        None,
    ));
    wait_sends(&fixture, 1).await;
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let state: String = db
        .query_row(
            "SELECT state FROM messaging_simplex_transfers WHERE file_id=70",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(state, "completed");
    drop(db);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn group_updates_relabel_and_leaves_never_verify() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(
        &fixture,
        Some(exchange.path()),
        &["1", "member-7"],
        &["2", "5", "7"],
    );
    enroll(&gateway, &fixture, "simplex-gupd", settings).await;

    let verified = |chat: &str| -> i64 {
        mercury_engine::db::open_current_read_only(root.path())
            .unwrap()
            .unwrap()
            .query_row(
                "SELECT count(*) FROM messaging_verified_destinations v
                 JOIN messaging_routes r ON r.id = v.route
                 WHERE r.room LIKE '%\"chat\":\"' || ?1 || '\"%'",
                [chat],
                |row| row.get(0),
            )
            .unwrap()
    };

    // A labelled non-join event upserts the chat with its current joined
    // state and verifies the access room.
    fixture.push_group_event("groupUpdated", 5, "extra");
    tokio::time::timeout(Duration::from_secs(10), async {
        while verified("5") == 0 {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("access group verifies on a non-join event");
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    let (label, joined): (String, i64) = db
        .query_row(
            "SELECT label, joined FROM messaging_simplex_chats WHERE kind='g' AND chat='5'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((label.as_str(), joined), ("extra", 1));
    drop(db);

    // A leave event never verifies the room.
    fixture.push_group_event("groupDeleted", 7, "gone");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(verified("7"), 0, "deleted groups stay unverified");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn singular_newchatitem_frames_deliver() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-single", settings).await;

    fixture.push_single_item(direct_item(1, 40, "solo", None, None));
    wait_sends(&fixture, 1).await;
    assert_eq!(
        fixture.sends()[0].messages[0]["msgContent"]["text"],
        "answer solo"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn batched_completions_mark_every_transfer_completed() {
    let root = tempfile::tempdir().unwrap();
    let exchange = tempfile::tempdir().unwrap();
    let fixture = Fixture::start().await;
    let model = Model::new().await.with_stock_adapter(crate::STOCK_ADAPTER);
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = settings_for(&fixture, Some(exchange.path()), &["1"], &[]);
    enroll(&gateway, &fixture, "simplex-batch", settings).await;

    std::fs::write(exchange.path().join("a.bin"), vec![b'a'; 4]).unwrap();
    std::fs::write(exchange.path().join("b.bin"), vec![b'b'; 4]).unwrap();
    for (item_id, file_id, name) in [(30_i64, 70_i64, "a.bin"), (31, 71, "b.bin")] {
        fixture.emit_item(direct_item(
            1,
            item_id,
            "",
            Some(file_info(file_id, name, 4, "rcvInvitation", None)),
            None,
        ));
    }
    tokio::time::timeout(Duration::from_secs(10), async {
        while !(fixture.receives().contains(&70) && fixture.receives().contains(&71)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();

    // Both deferred items complete in the same burst; the engine may coalesce
    // the second completion into the first delivery.
    for (item_id, file_id, name) in [(30_i64, 70_i64, "a.bin"), (31, 71, "b.bin")] {
        fixture.emit_item(direct_item(
            1,
            item_id,
            "",
            Some(file_info(file_id, name, 4, "rcvComplete", Some(name))),
            None,
        ));
    }
    let db = mercury_engine::db::open_current_read_only(root.path())
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let rows: Vec<String> = db
                .prepare("SELECT state FROM messaging_simplex_transfers ORDER BY file_id")
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            if rows.len() == 2 && rows.iter().all(|state| state == "completed") {
                break;
            }
            if rows.len() == 2
                && rows
                    .iter()
                    .all(|state| state != "requested" && state != "pending" && state != "receiving")
            {
                panic!("transfers settled without completing: {rows:?}");
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .expect("both transfers complete");
    drop(db);
    gateway.shutdown().await.unwrap();
}
