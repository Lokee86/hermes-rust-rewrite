use super::*;

#[tokio::test]
async fn quit_and_logout_invalidate_nick_identity_before_reuse() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-reuse", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-reuse").await;
    fixture.push(":old!u@h JOIN #mercury alice :Alice");
    fixture.push("@msgid=first :old!u@h PRIVMSG mercury :joined");
    assert_eq!(wait_sends(&fixture, 1).await[0].text, "answer joined");
    fixture.push(":old!u@h QUIT :gone");
    fixture.push("@msgid=second :old!u@h PRIVMSG mercury :reused");
    fixture.push("@msgid=untrusted :bob!u@h PRIVMSG #mercury :nick only");
    fixture.push("@account=alice;msgid=no-run :new!u@h PRIVMSG mercury :/stop");
    fixture.push("@account=alice;msgid=steer :new!u@h PRIVMSG mercury :/steer next");
    fixture.push("@account=alice;msgid=redirect :new!u@h PRIVMSG mercury :/redirect later");
    fixture.push(":old!u@h ACCOUNT alice");
    fixture.push("@account=*;msgid=third :old!u@h PRIVMSG mercury :logged out");
    fixture.push("@msgid=fourth :old!u@h PRIVMSG mercury :anonymous");
    fixture.push("@account=alice;msgid=last :new!u@h PRIVMSG mercury :done");
    let sends = wait_sends(&fixture, 2).await;
    assert_eq!(sends[1].text, "answer done");
    assert_eq!(model.requests().len(), 2);
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn whois_end_resolves_pending_probe() {
    let connection = test_connection(Default::default());
    let (sender, receiver) = oneshot::channel();
    lock(&connection.shared)
        .whois
        .insert("alice".into(), sender);
    let line = parse_line(":server 318 mercury alice :End of /WHOIS list").unwrap();
    crate::client::handle_whois_end(&connection, &line);
    assert_eq!(receiver.await.unwrap(), None);
    assert!(lock(&connection.shared).whois.is_empty());
}

#[tokio::test]
async fn registration_learns_isupport_before_nickserv_notice() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start_tls(|state| {
        state.nickserv = Some(("alice".into(), "fixture-secret".into()));
        state.case_mapping = "ascii".into();
        state.early_notice = Some(
            ":NickServ!service@server NOTICE mercury :You are now identified for alice".into(),
        );
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = tls_settings(fixture.port(), fixture.ca().unwrap());
    settings["auth"] = json!("nickserv");
    settings["nickserv_account"] = json!("alice");
    dispatch(
        &gateway,
        "messaging.profile.irc.create",
        &json!({"name": "irc-isup", "settings": settings, "enabled": true}),
        true,
    )
    .await
    .unwrap();
    let lease = gateway
        .begin_adapter_enrollment("irc-isup", Duration::from_secs(60))
        .await
        .unwrap();
    gateway
        .complete_adapter_enrollment(
            "irc-isup",
            &lease.id,
            EnrollmentCredential::new("fixture-secret".into()).unwrap(),
        )
        .await
        .unwrap();
    let status = wait_ready(&gateway, "irc-isup").await;
    assert_eq!(status["verification"]["irc-isup"]["casemapping"], "ascii");
    assert!(
        fixture
            .state
            .lock()
            .unwrap()
            .nickserv_identifies
            .iter()
            .any(|line| line == "IDENTIFY alice fixture-secret"),
        "registration must still identify after the early notice"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn alt_nick_exhaustion_stops_the_connection() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|state| {
        state.nicks_in_use = ["mercury".into(), "mercury2".into()].into_iter().collect();
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let mut settings = plaintext_settings(fixture.port());
    settings["alt_nicks"] = json!(["mercury2"]);
    configure(&gateway, "irc-alts", settings).await;
    wait_status(&gateway, |status| {
        status["connections"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["name"] == "irc-alts" && row["health"] == "configuration")
        })
    })
    .await;
    assert!(
        fixture
            .received()
            .iter()
            .filter(|line| line.starts_with("NICK"))
            .count()
            <= 2,
        "alt nick retries must advance the index: {:?}",
        fixture.received()
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn account_lines_update_identity_and_reconnect_on_self_change() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-acct", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-acct").await;

    fixture.push(":mercury!u@h ACCOUNT *");
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        fixture.connections(),
        1,
        "clearing an unset account is a no-op"
    );

    fixture.push(":mercury!u@h ACCOUNT staff");
    fixture.wait_connections(2).await;
    // Lines pushed during the new registration would be dropped, so wait for
    // the second connection's post-registration JOIN before driving it.
    fixture.wait_received("JOIN #mercury", 2).await;

    fixture.push(":alice!u@h ACCOUNT alice");
    fixture.push("@msgid=a1 :alice!u@h PRIVMSG mercury :tagged");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].text, "answer tagged");
    assert!(
        fixture.whois_requests().is_empty(),
        "account-notify must satisfy the lookup without WHOIS"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn free_channel_replies_to_unaddressed_chatter() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-free", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-free").await;
    fixture.push("@account=alice;msgid=f1 :alice!u@h PRIVMSG #mercury :unaddressed chatter");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].target, "#mercury");
    assert_eq!(sends[0].text, "answer unaddressed chatter");
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn error_and_auth_numerics_drive_reconnects() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-err", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-err").await;

    // The reconnect's registration fails with a 904 credentials numeric.
    fixture.state.lock().unwrap().early_notice =
        Some(":server 904 mercury :SASL authentication failed".into());
    fixture.push(":server ERROR :closing");
    fixture.wait_connections(2).await;
    wait_status(&gateway, |status| {
        status["connections"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["name"] == "irc-err" && row["health"] == "credentials")
        })
    })
    .await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn session_auth_numerics_force_reconnect() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-authnum", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-authnum").await;

    fixture.push(":server 464 mercury :Password incorrect");
    fixture.wait_connections(2).await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn cap_notify_drops_removed_capabilities() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-caps", plaintext_settings(fixture.port())).await;
    let status = wait_ready(&gateway, "irc-caps").await;
    assert!(
        status["verification"]["irc-caps"]["capabilities"]
            .as_array()
            .unwrap()
            .contains(&json!("multi-prefix"))
    );

    fixture.push(":server CAP mercury DEL :multi-prefix");
    wait_status(&gateway, |status| {
        status["verification"]["irc-caps"]["capabilities"]
            .as_array()
            .is_some_and(|caps| !caps.contains(&json!("multi-prefix")))
    })
    .await;
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn rate_limit_numeric_defers_sends() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-slow", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-slow").await;

    fixture.push(":server 439 mercury :Please wait");
    fixture.push("@account=alice;msgid=r1 :alice!u@h PRIVMSG mercury :later");
    let deferred = Instant::now();
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].text, "answer later");
    assert!(
        deferred.elapsed() >= Duration::from_millis(900),
        "439 must defer outbound sends by the retry window"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn names_end_confirms_join_without_self_echo() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|state| {
        state.skip_join_echo = true;
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-names", plaintext_settings(fixture.port())).await;
    let status = wait_ready(&gateway, "irc-names").await;
    assert_eq!(
        status["verification"]["irc-names"]["channels"]["#mercury"], true,
        "366 must confirm the join when the server skips the echo"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn extended_join_records_the_sender_account() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-ext", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-ext").await;

    fixture.push(":alice!u@h JOIN #mercury alice :Alice");
    fixture.push("@msgid=e1 :alice!u@h PRIVMSG mercury :joined");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].text, "answer joined");
    assert!(
        fixture.whois_requests().is_empty(),
        "extended-join must satisfy the account without WHOIS"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn stop_and_steer_controls_dispatch() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-ctl", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-ctl").await;

    fixture.push("@account=alice;msgid=sw1 :alice!u@h PRIVMSG #mercury :mercury: steer wait");
    wait_turns(&model, 1).await;

    fixture.push("@account=alice;msgid=steerx :alice!u@h PRIVMSG #mercury :mercury: /steer");
    tokio::time::sleep(Duration::from_millis(400)).await;
    let status = gateway.messaging_status().await.unwrap();
    assert!(
        status["input"]
            .as_array()
            .is_some_and(|rows| !rows.iter().any(|row| row["id"] == "irc:fixture:steerx")),
        "a bare /steer must be ignored: {status}"
    );

    fixture.push("@account=alice;msgid=steerg :alice!u@h PRIVMSG #mercury :mercury: /steer go");
    wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "irc:fixture:steerg" && row["reason"] == "applied")
        })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        model.requests().len(),
        1,
        "steer must wait for the running turn instead of pre-empting it"
    );
    model.release_waiting_turn();
    wait_turns(&model, 2).await;

    fixture.push("@account=alice;msgid=holdm :alice!u@h PRIVMSG #mercury :mercury: hold");
    wait_turns(&model, 3).await;
    fixture.push("@account=alice;msgid=stopm :alice!u@h PRIVMSG #mercury :mercury: /stop");
    wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "irc:fixture:stopm" && row["reason"] == "applied")
        })
    })
    .await;
    wait_status(&gateway, |status| {
        input_row(status, "irc:fixture:holdm")["state"] == "done"
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        model.requests().len(),
        3,
        "interrupt must abort the turn instead of queueing a new request"
    );
    gateway.shutdown().await.unwrap();
}

#[tokio::test]
async fn history_batch_ignores_cached_accounts() {
    let root = tempfile::tempdir().unwrap();
    let fixture = Fixture::start(|state| {
        state.history = vec![
            HistoryMessage {
                msgid: "h1".into(),
                nick: "alice".into(),
                account: Some("alice".into()),
                text: "mercury: tagged".into(),
            },
            HistoryMessage {
                msgid: "h2".into(),
                nick: "alice".into(),
                account: None,
                text: "mercury: untagged".into(),
            },
        ];
        state.history_extra = vec!["@batch={batch} :alice!u@h ACCOUNT alice".into()];
    })
    .await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    configure(&gateway, "irc-hist", plaintext_settings(fixture.port())).await;
    wait_ready(&gateway, "irc-hist").await;
    fixture.push("@account=alice;msgid=h1 :alice!u@h PRIVMSG #mercury :mercury: tagged");
    let sends = wait_sends(&fixture, 1).await;
    assert_eq!(sends[0].text, "answer tagged");
    wait_status(&gateway, |status| {
        status["input"].as_array().is_some_and(|rows| {
            rows.iter()
                .any(|row| row["id"] == "irc:fixture:h1" && row["state"] == "done")
        })
    })
    .await;
    gateway.shutdown().await.unwrap();

    let resumed = model.gateway(root.path(), vec![]).await;
    wait_ready(&resumed, "irc-hist").await;
    tokio::time::timeout(Duration::from_secs(15), async {
        while fixture
            .history_requests()
            .iter()
            .all(|request| !request.contains("AFTER #mercury msgid=h1"))
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("history repair request");
    tokio::time::sleep(Duration::from_millis(500)).await;
    let status = resumed.messaging_status().await.unwrap();
    assert!(
        status["input"]
            .as_array()
            .unwrap()
            .iter()
            .all(|row| row["id"] != "irc:fixture:h2"),
        "batch lines must not borrow live account cache: {status}"
    );
    resumed.shutdown().await.unwrap();
}

#[tokio::test]
async fn whois_end_without_account_removes_the_stale_mapping() {
    let root = tempfile::tempdir().unwrap();
    // No WHOIS account data: the fixture replies 311 + 318 only.
    let fixture = Fixture::start(|_| {}).await;
    let model = model().await;
    let gateway = model.gateway(root.path(), vec![]).await;
    let settings = plaintext_settings(fixture.port());
    configure(&gateway, "irc-whois-end", settings).await;
    wait_ready(&gateway, "irc-whois-end").await;
    fixture.push("@account=alice;msgid=whois-end-1 :alice!u@h PRIVMSG mercury :hello");
    wait_sends(&fixture, 1).await;
    let route = {
        let db = rusqlite::Connection::open(root.path().join("mercury.db")).unwrap();
        let room = serde_json::to_string(&Room {
            kind: RoomKind::Direct,
            chat: ALICE.into(),
            thread: None,
        })
        .unwrap();
        db.query_row(
            "SELECT id FROM messaging_routes WHERE room = ?1",
            [room],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    // Quitting clears the in-memory nick map but keeps the stored mapping, so
    // the next send to the account room must verify the nick with a WHOIS.
    fixture.push(":alice!u@h QUIT :gone");
    fixture.push("PING :sync");
    tokio::time::timeout(Duration::from_secs(5), async {
        while !fixture.received().iter().any(|l| l == "PONG :sync") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    dispatch(
        &gateway,
        "messaging.send",
        &json!({"route": route, "request_id": "whois-end", "text": "still there?"}),
        true,
    )
    .await
    .unwrap();
    // The 318 end-of-WHOIS resolves the request to "no account": the stored
    // mapping is removed and the send is rejected instead of retried forever.
    let db = rusqlite::Connection::open(root.path().join("mercury.db")).unwrap();
    tokio::time::timeout(Duration::from_secs(8), async {
        while db
            .query_row(
                "SELECT COUNT(*) FROM messaging_irc_accounts WHERE account='alice'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .unwrap()
            != 0
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert!(fixture.whois_requests().iter().any(|nick| nick == "alice"));
    assert_eq!(fixture.sends().len(), 1);
    gateway.shutdown().await.unwrap();
}
