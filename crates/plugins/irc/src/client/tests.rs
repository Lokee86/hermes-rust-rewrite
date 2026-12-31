use super::*;
use crate::tests::test_connection;

#[test]
fn control_commands_require_the_right_arguments() {
    for command in ["set-home", "sethome"] {
        assert!(matches!(parse_command(command, ""), Some(Command::SetHome)));
    }
    assert!(
        matches!(parse_command("bg", "work"), Some(Command::Background {text}) if text=="work")
    );
    assert!(parse_command("bg", "").is_none());
    assert!(
        matches!(parse_command("skill", "check  here"), Some(Command::UseSkill{skill,input}) if skill=="check" && input=="here")
    );
    assert!(parse_command("skill", "check").is_none());
    assert!(parse_command("other", "").is_none());
    assert!(parse_command("fetch-result", "").is_none());
    assert!(matches!(parse_command("reset", ""), Some(Command::Reset)));
    assert!(
        matches!(parse_command("cpa","arg"),Some(Command::Cpa{args,private:false}) if args=="arg")
    );
    assert!(matches!(
        parse_command("voice", "off"),
        Some(Command::SpokenReplies {
            change: SpokenReplyChange::Set(SpokenReplyMode::Off)
        })
    ));
    assert!(matches!(
        parse_command("voice", "notes"),
        Some(Command::SpokenReplies {
            change: SpokenReplyChange::Set(SpokenReplyMode::VoiceNotes)
        })
    ));
    assert!(matches!(parse_command("status", ""), Some(Command::Status)));
    assert!(matches!(parse_command("queue", ""), Some(Command::Queue)));
    assert!(matches!(
        parse_command("history", ""),
        Some(Command::History)
    ));
    assert!(matches!(
        parse_command("model", ""),
        Some(Command::ModelPicker)
    ));
    assert!(matches!(
        parse_command("mute", ""),
        Some(Command::Mute { .. })
    ));
    assert!(matches!(
        parse_command("voice", "on"),
        Some(Command::SpokenReplies {
            change: SpokenReplyChange::Set(SpokenReplyMode::Always)
        })
    ));
    assert!(matches!(
        prompt_response("approve", ""),
        Some(Response::Approve)
    ));
    assert!(matches!(
        prompt_response("approve-session", ""),
        Some(Response::ApproveForSession)
    ));
    assert!(matches!(
        prompt_response("approve-always", ""),
        Some(Response::ApprovePersistently)
    ));
    assert!(matches!(prompt_response("deny", ""), Some(Response::Deny)));
    assert!(prompt_response("answer", "").is_none());
    assert!(matches!(prompt_response("answer","42"),Some(Response::Clarify(s)) if s=="42"));
    assert!(
        matches!(parse_command("model","abc"),Some(Command::SelectModel{model}) if model=="abc")
    );
    assert!(
        matches!(parse_command("fetch-result","id"),Some(Command::FetchResult{action}) if action=="id")
    );
    assert!(matches!(
        parse_command("voice", "toggle"),
        Some(Command::SpokenReplies {
            change: SpokenReplyChange::Toggle
        })
    ));
    assert!(valid_msgid("id-1"));
    assert!(valid_msgid(&"a".repeat(256)));
    for line in [
        "BATCH +id chathistory #c",
        "@batch=id PRIVMSG #c :hi",
        "PING :now",
        "FAIL CHATHISTORY INVALID_TARGET :gone",
    ] {
        assert!(is_history_line(&parse_line(line).unwrap()));
    }
    assert!(!is_history_line(&parse_line("PRIVMSG #c :live").unwrap()));
    for id in ["", "one two", "bad\u{7}", &"a".repeat(257)] {
        assert!(!valid_msgid(id));
    }
}

#[test]
fn connection_evidence_is_scoped_and_expires() {
    let c = test_connection(Default::default());
    assert_ne!(next_label(&c), next_label(&c));
    assert!(!channel_joined(&c, "#absent"));
    let _rx = register_pending(&c, "label".into());
    remove_pending(&c, "label");
    assert!(lock(&c.pending).is_empty());
    handle_cap(&c, &parse_line(":server CAP * ACK :sasl").unwrap());
    assert!(lock(&c.shared).caps.contains("sasl"));
    assert_eq!(receipt_timeout(), Duration::from_secs(10));
    assert_eq!(PROMPT_MS, 900_000);
    assert_eq!(EVIDENCE_MS, 86_400_000);
    assert_ne!(echo_key("alice", "x"), echo_key("bob", "x"));
    handle_cap(
        &c,
        &parse_line(":server CAP * DEL :labeled-response").unwrap(),
    );
    assert!(!supports_labeled(&c));
    assert_eq!(
        reconnect_delay(Duration::from_millis(250)),
        Duration::from_millis(500)
    );
    assert_eq!(
        reconnect_delay(Duration::from_secs(4)),
        Duration::from_secs(5)
    );
    handle_fail(&c, &parse_line("FAIL PRIVMSG RATE_LIMIT :fast").unwrap());
    assert!(retry_after(&c).unwrap() > Instant::now());
    lock(&c.shared)
        .nick_accounts
        .insert("alice".into(), "a".into());
    handle_quit(&c, &parse_line(":Alice!u@host QUIT :gone").unwrap());
    assert!(lock(&c.shared).nick_accounts.is_empty());
    assert!(matches!(
        gateway_failure(GatewayError::StaleConnection),
        LineFailure::Stopped
    ));
    assert!(matches!(
        gateway_failure(GatewayError::Forbidden),
        LineFailure::Retryable
    ));
    handle_batch(&c, &parse_line("BATCH +id chathistory #mercury").unwrap());
    assert!(lock(&c.shared).history.is_none());
    lock(&c.shared).history_pending = true;
    handle_batch(&c, &parse_line("BATCH +id other #mercury").unwrap());
    assert!(lock(&c.shared).history.is_none());
    handle_isupport(
        &c,
        &parse_line(
            ":server 005 mercury CASEMAPPING=ascii CHANTYPES=! LINELEN=768 PREFIX=(v)+ :supported",
        )
        .unwrap(),
    );
    {
        let state = lock(&c.shared);
        assert_eq!(state.line_limit, 768);
        assert_eq!(state.case_mapping, CaseMapping::Ascii);
        assert_eq!(state.chantypes, "!");
        assert_eq!(state.prefix, "(v)+");
    }
    let (tx, mut rx) = oneshot::channel();
    lock(&c.shared).whois.insert("alice".into(), tx);
    handle_whois_end(
        &c,
        &parse_line(":server 401 mercury Alice :no such nick").unwrap(),
    );
    assert_eq!(rx.try_recv().unwrap(), None);
    for prefix in ["another!u@host", "server"] {
        let line = parse_line(&format!(
            ":{prefix} NOTICE mercury :You are now identified for Alice"
        ))
        .unwrap();
        assert_eq!(is_nickserv_confirmation(&line, "Alice"), Ok(false));
    }
}

#[tokio::test]
async fn registration_rejects_early_authentication_and_tracks_capability_changes() {
    let c = test_connection(Default::default());
    let mut caps = CapabilitiesInFlight::default();
    let (stream, _peer) = tokio::io::duplex(1024);
    let (_, mut writer) = tokio::io::split(Box::new(stream) as BoxStream);
    for (raw, expected) in [
        ("ERROR :gone", Err(ConnectionFailure::Retryable)),
        (
            ":server 465 * :banned",
            Err(ConnectionFailure::Configuration),
        ),
        ("PING :keepalive", Ok(true)),
        (
            ":server 904 * :rejected",
            Err(ConnectionFailure::Credentials),
        ),
        (":server 903 * :unsolicited", Ok(false)),
        ("AUTHENTICATE +", Ok(false)),
        (":server CAP * NAK :echo-message", Ok(true)),
        (":server CAP * NEW :sasl", Ok(true)),
    ] {
        let result = caps
            .negotiate(
                &c.settings,
                None,
                &parse_line(raw).unwrap(),
                &mut writer,
                "mercury",
                &mut None,
            )
            .await;
        assert_eq!(result, expected);
    }
    assert!(caps.cap_end_sent);
    assert!(caps.offered.contains("sasl"));
    caps.receive(
        &c.settings,
        &parse_line(":server CAP * ACK :sasl").unwrap(),
        &mut writer,
    )
    .await
    .unwrap();
    assert!(!caps.sasl_started);
    caps.acked.insert("sasl".into());
    caps.receive(
        &c.settings,
        &parse_line(":server CAP * DEL :sasl").unwrap(),
        &mut writer,
    )
    .await
    .unwrap();
    assert!(!caps.offered.contains("sasl"));
    assert!(!caps.acked.contains("sasl"));
    let mut settings = c.settings.clone();
    settings.auth = Auth::Sasl;
    assert_eq!(
        identify(&settings, "mercury", false, None, &mut writer).await,
        Err(ConnectionFailure::Credentials)
    );
    assert_eq!(
        authenticate(
            &settings,
            None,
            &parse_line("AUTHENTICATE *").unwrap(),
            &mut writer
        )
        .await,
        Err(ConnectionFailure::Credentials)
    );
    let mut legacy = CapabilitiesInFlight::default();
    legacy
        .negotiate(
            &settings,
            None,
            &parse_line(":server 421 * CAP :unknown").unwrap(),
            &mut writer,
            "mercury",
            &mut None,
        )
        .await
        .unwrap();
    assert!(legacy.cap_end_sent);
    legacy
        .receive(
            &settings,
            &parse_line(":server CAP * LS :sasl").unwrap(),
            &mut writer,
        )
        .await
        .unwrap();
    assert!(!legacy.cap_req_sent);
}

#[tokio::test]
async fn cap_ls_waits_for_last_fragment_before_requesting_sasl() {
    let c = test_connection(Default::default());
    let mut settings = c.settings.clone();
    settings.auth = Auth::Sasl;
    let mut caps = CapabilitiesInFlight::default();
    let (stream, mut peer) = tokio::io::duplex(1024);
    let (_, mut writer) = tokio::io::split(Box::new(stream) as BoxStream);
    caps.receive(
        &settings,
        &parse_line(":server CAP * LS * :multi-prefix").unwrap(),
        &mut writer,
    )
    .await
    .unwrap();
    assert!(!caps.cap_req_sent);
    assert!(!caps.cap_end_sent);
    caps.receive(
        &settings,
        &parse_line(":server CAP * LS :multi-prefix sasl").unwrap(),
        &mut writer,
    )
    .await
    .unwrap();
    assert!(caps.cap_req_sent);
    assert!(caps.offered.contains("sasl"));
    let mut buffer = [0u8; 256];
    let read = tokio::io::AsyncReadExt::read(&mut peer, &mut buffer)
        .await
        .unwrap();
    let sent = String::from_utf8_lossy(&buffer[..read]);
    assert!(sent.starts_with("CAP REQ :"), "{sent}");
    assert!(sent.split_whitespace().any(|cap| cap == "sasl"), "{sent}");
}

#[cfg(test)]
#[tokio::test]
async fn line_reader_bounds_the_whole_frame() {
    let (stream, mut peer) = tokio::io::duplex(64);
    let (read, _) = tokio::io::split(Box::new(stream) as BoxStream);
    let mut reader = LineReader::new(read, 4);
    peer.write_all(b"1234\n12345\n").await.unwrap();
    assert_eq!(reader.read_line().await.unwrap().as_deref(), Some("1234"));
    assert!(reader.read_line().await.is_err());
}
