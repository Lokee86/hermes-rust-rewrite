use super::*;
use mercury_gateway_core::messaging::{
    DeliveryBody, DeliveryIntent, DeliveryPart, DeliveryResult, Message, ResolvedEffect, Room,
    RoomKind, SendAttempt,
};

fn identity() -> Identity {
    Identity {
        connector: "wss://connector.example/relay".into(),
        gateway_id: "alpha".into(),
        tenant: "org".into(),
        bot_id: "12345".into(),
    }
}

#[test]
fn only_the_intended_secure_connector_can_receive_credentials() {
    for url in [
        "http://example.com",
        "ws://example.com/relay",
        "https://user:key@host",
        "https://host/?token=secret",
        "https://host/path",
        "https://host/relay#fragment",
        "https://host/relay/enroll",
        "file:///tmp/test",
    ] {
        let mut id = identity();
        id.connector = url.into();
        assert!(id.endpoint().is_err(), "{url}");
    }
    assert_eq!(
        identity().endpoint().unwrap().as_str(),
        "https://connector.example/relay"
    );
    let mut id = identity();
    id.gateway_id = "other:tenant".into();
    assert!(id.endpoint().is_err());
    id.gateway_id.clear();
    assert!(id.endpoint().is_err());
    id.gateway_id = "x".repeat(129);
    assert!(id.endpoint().is_err());
}

#[test]
fn changing_a_binding_replaces_the_grant_but_policy_edits_keep_it() {
    let identity = identity();
    let old = json!({"identity":identity,"users":["42"]});
    let create = |settings| configure(Path::new("."), settings);
    let config = create(old.clone()).unwrap();
    assert_eq!(config.policy.users, BTreeSet::from(["42".to_owned()]));
    assert_eq!(config.factory.descriptor().capabilities, Capabilities::TEXT);
    let mut new = old.clone();
    new["users"] = json!(["71"]);
    assert!(!(STOCK_ADAPTER.replace_credential)(&old, &new));
    for key in ["connector", "gateway_id", "tenant", "bot_id"] {
        let mut other = old.clone();
        other["identity"][key] = json!("other");
        assert!((STOCK_ADAPTER.replace_credential)(&old, &other));
    }
    for users in [json!([]), json!(["-42"]), json!(["42:8"]), json!(["0"])] {
        assert!(create(json!({"identity":identity,"users":users})).is_err());
    }
    assert!(create(json!({"identity":identity,"users":["7"],"secret":"no"})).is_err());
}

#[tokio::test]
async fn enrollment_redeems_once_and_never_retains_or_echoes_unrelated_tokens() {
    let mut server = Connector::new().await;
    let id = server.identity("alpha");
    let grant = id.enroll("owner-access", "once-alpha").await.unwrap();
    for value in [
        "owner-access",
        "once-alpha",
        "unused-delivery",
        "private-platform-token",
    ] {
        assert!(!grant.secret().contains(value));
    }
    let error = id.enroll("owner-access", "once-alpha").await.err().unwrap();
    assert!(error.to_string().contains("409"));
    assert!(!format!("{error:#}").contains("private"));
    let rejected = Factory::new(server.identity("bravo"))
        .connect_enrolled(grant.clone(), CancellationToken::new())
        .await;
    assert!(matches!(rejected, Err(ConnectionFailure::Credentials)));
    assert!(server.sessions.try_recv().is_err());
    let factory = Factory::new(id.clone())
        .connect_enrolled(grant.clone(), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(factory.account, "12345");
    let proof = factory.adapter.verified_installation().unwrap();
    assert_eq!(proof.installation, format!("{}/alpha", server.origin));
    assert_eq!(proof.tenant.as_deref(), Some("org"));
    drop(server.connected("alpha").await);
    let forged = EnrollmentCredential::new(grant.secret().replace("gateway-key", "other")).unwrap();
    assert!(matches!(
        Factory::new(id.clone())
            .connect_enrolled(forged, CancellationToken::new())
            .await,
        Err(ConnectionFailure::Credentials)
    ));
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        Factory::new(id.clone())
            .connect_enrolled(grant, cancelled)
            .await,
        Err(ConnectionFailure::Stopped)
    ));
    assert!(server.sessions.try_recv().is_err());
}

#[tokio::test]
async fn enrollment_refuses_redirects_wrong_tenants_and_oversized_responses() {
    let server = Connector::new().await;
    let mut wrong = server.identity("alpha");
    wrong.tenant = "different".into();
    assert!(wrong.enroll("owner-access", "once-alpha").await.is_err());
    for (id, expected) in [("redirect", "307"), ("oversized", "Oversized")] {
        let error = server
            .identity(id)
            .enroll("owner-access", &format!("once-{id}"))
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains(expected));
        assert!(!format!("{error:#}").contains("private-response"));
    }
    for label in ["unsupported", "misrouted", "foreign"] {
        let id = server.identity(label);
        let grant = id
            .enroll("owner-access", &format!("once-{label}"))
            .await
            .unwrap();
        assert!(matches!(
            Factory::new(id.clone())
                .connect_enrolled(grant, CancellationToken::new())
                .await,
            Err(ConnectionFailure::Configuration)
        ));
        assert_eq!(server.attempts.lock().unwrap()[label].len(), 1);
    }
}

#[tokio::test]
async fn a_cold_credential_close_gets_one_bounded_redial() {
    let mut server = Connector::new().await;
    for (label, expected_attempts) in [("cold-once", 2), ("cold-always", 2)] {
        let id = server.identity(label);
        let grant = id
            .enroll("owner-access", &format!("once-{label}"))
            .await
            .unwrap();
        let started = tokio::time::Instant::now();
        let result = timeout(WAIT, Factory::new(id.clone()).connect_enrolled(grant, CancellationToken::new()))
            .await
            .unwrap();
        if label == "cold-once" {
            assert_eq!(result.unwrap().account, "12345");
            drop(server.connected(label).await);
        } else {
            assert!(matches!(result, Err(ConnectionFailure::Credentials)));
            assert!(server.sessions.try_recv().is_err());
        }
        assert!(started.elapsed() >= id.dial_delay() + Duration::from_millis(250));
        let attempts = server.attempts.lock().unwrap();
        let keys = &attempts[label];
        assert_eq!(keys.len(), expected_attempts);
        assert_ne!(keys[0], keys[1]);
    }
}

#[tokio::test]
async fn two_connector_origins_with_identical_ids_cannot_share_a_binding_or_grant() {
    let a = Connector::new().await;
    let b = Connector::new().await;
    let first = a.identity("gateway");
    let second = b.identity("gateway");
    let grant = first.enroll("owner-access", "once-gateway").await.unwrap();
    let other = second.enroll("owner-access", "once-gateway").await.unwrap();
    assert!(matches!(
        Factory::new(second.clone())
            .connect_enrolled(grant.clone(), CancellationToken::new())
            .await,
        Err(ConnectionFailure::Credentials)
    ));
    let left = Factory::new(first)
        .connect_enrolled(grant, CancellationToken::new())
        .await
        .unwrap();
    let right = Factory::new(second)
        .connect_enrolled(other, CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(left.account, right.account);
    let left = left.adapter.verified_installation().unwrap();
    let right = right.adapter.verified_installation().unwrap();
    assert_ne!(left.installation, right.installation);
}

#[test]
fn gateway_dials_are_staggered_within_the_owner_retry_window() {
    let mut settings = identity();
    let mut waits = BTreeSet::new();
    for n in 0..16 {
        settings.gateway_id = format!("gateway-{n}");
        let wait = settings.dial_delay();
        assert!(wait < Duration::from_millis(250));
        assert_eq!(wait, settings.dial_delay());
        waits.insert(wait);
    }
    assert!(waits.len() > 1);
}

#[test]
fn descriptors_require_v1_and_send_but_allow_the_legacy_operation_list() {
    for (key, value) in [
        ("contract_version", json!(2)),
        ("label", json!(" ")),
        ("markdown_dialect", json!("")),
        ("platform", json!("discord")),
        ("supported_ops", json!(["edit"])),
        ("len_unit", json!("bytes")),
        ("max_message_length", json!(-1)),
    ] {
        let mut offer = descriptor();
        offer[key] = value;
        assert!(matches!(
            wire::negotiate(&offer),
            Err(ConnectionFailure::Configuration)
        ));
    }
    let mut offer = descriptor();
    offer["supported_ops"] = json!([]);
    assert!(wire::negotiate(&offer).is_ok());
    offer.as_object_mut().unwrap().remove("supported_ops");
    assert!(wire::negotiate(&offer).is_ok());
}

#[test]
fn private_text_rejects_conflicting_identities_threads_and_mixed_media() {
    let id = identity();
    let frame = input("42", "a", "hello");
    let received = wire::inbound(&frame, &id).unwrap();
    assert_eq!(received.sender.id, "42");
    assert_eq!(received.room.chat, "42");
    assert_eq!(received.id, "telegram:42:8");
    assert_eq!(received.reply_anchor.as_deref(), Some("8"));
    assert_ne!(
        wire::inbound(&input("7", "b", "hello"), &id).unwrap().id,
        received.id
    );
    for (key, value) in [
        ("chat_type", "group"),
        ("chat_id", "-1"),
        ("thread_id", "8"),
        ("parent_chat_id", "7"),
        ("scope_id", "another"),
        ("guild_id", "another"),
        ("user_id", "8"),
        ("platform", "discord"),
        ("bot_id", "other"),
        ("tenant", "other"),
        ("profile", "other"),
        ("message_id", "9"),
        ("prospective_thread_id", "7"),
    ] {
        let mut invalid = frame.clone();
        invalid["event"]["source"][key] = json!(value);
        assert!(wire::inbound(&invalid, &id).is_none(), "{key}");
    }
    for (key, value) in [
        ("media_urls", json!(["https://example.invalid"])),
        ("media", json!([{"kind":"image"}])),
        ("message_type", json!("command")),
        ("prompt_response", json!({})),
        ("message_id", json!("0")),
        ("message_id", json!("8:7")),
        ("text", json!(" \n")),
        ("message_id", json!(null)),
    ] {
        let mut invalid = frame.clone();
        invalid["event"][key] = value;
        assert!(wire::inbound(&invalid, &id).is_none(), "{key}");
    }
    let mut empty_media = frame;
    empty_media["event"]["media_urls"] = json!([]);
    empty_media["event"]["source"]["gateway_id"] = json!("alpha");
    empty_media["event"]["source"]["message_id"] = json!("8");
    assert_eq!(wire::inbound(&empty_media, &id), Some(received));
}

#[tokio::test]
async fn queued_replies_must_still_fit_the_reconnected_socket() {
    use mercury_gateway_core::messaging::{PreparationFailure, ResolvedEffect, SendAttempt};

    let mut descriptor = descriptor();
    descriptor["max_message_length"] = json!(2);
    let two = wire::negotiate(&descriptor).unwrap();
    descriptor["max_message_length"] = json!(1);
    let one = wire::negotiate(&descriptor).unwrap();
    let mut intent = DeliveryIntent {
        id: "reply".into(),
        room: Room {
            kind: RoomKind::Direct,
            chat: "42".into(),
            thread: None,
        },
        body: DeliveryBody::Reply(Message::text("😀")),
        reply_anchor: Some("8".into()),
        edit_target: None,
    };
    assert_eq!(one.prepare(&intent), Err(PreparationFailure::Rejected));
    let mut attempt = SendAttempt {
        delivery_id: intent.id.clone(),
        part: 0,
        attempt: 1,
        reply_anchor: intent.reply_anchor.clone(),
        payload: two.prepare(&intent).unwrap().remove(0),
        effect: ResolvedEffect {
            retransmission: false,
            transport: None,
            dependencies: vec![],
            marker: None,
            recipients: BTreeSet::new(),
        },
    };
    let (socket, _peer) = socket_pair().await;
    let session = session::Session::new(
        socket,
        &identity(),
        "https://connector.example".into(),
        wire::negotiate(&descriptor).unwrap(),
        std::sync::Arc::new(std::sync::Mutex::new(crate::redial::Dial::new())),
        1,
    );
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        timeout(WAIT, session.queue(attempt.clone(), cancelled))
            .await
            .unwrap(),
        DeliveryResult::Retryable { .. }
    ));
    let send = |attempt: &SendAttempt| two.outbound(attempt, "12345", "request");
    let frame = send(&attempt).unwrap();
    assert_eq!(frame["action"]["reply_to"], "8");
    assert_eq!(frame["action"]["content"], "😀");
    assert!(one.outbound(&attempt, "12345", "request").is_none());
    attempt.reply_anchor = Some("invalid".into());
    assert!(send(&attempt).is_none());
    attempt.reply_anchor = None;
    attempt.payload.edit_target = Some("7".into());
    assert!(send(&attempt).is_none());
    attempt.payload.edit_target = None;
    intent.edit_target = Some("7".into());
    assert_eq!(two.prepare(&intent), Err(PreparationFailure::Unsupported));
    intent.edit_target = None;
    let media = serde_json::from_value(json!({"text":"a","attachments":[{"id":"1","name":"one"}]}))
        .unwrap();
    intent.body = DeliveryBody::Reply(media);
    attempt.payload.body = intent.body.clone();
    assert_eq!(two.prepare(&intent), Err(PreparationFailure::Unsupported));
    assert!(send(&attempt).is_none());
    attempt.payload.body = DeliveryBody::Reply(Message::text(" "));
    assert!(send(&attempt).is_none());
}

#[test]
fn a_cold_send_requires_a_direct_destination_and_obeys_the_negotiated_units() {
    let mut offer = descriptor();
    offer["max_message_length"] = json!(3);
    let limits = wire::negotiate(&offer).unwrap();
    let mut intent = DeliveryIntent {
        id: "a".into(),
        room: Room {
            kind: RoomKind::Direct,
            chat: "42".into(),
            thread: None,
        },
        body: DeliveryBody::Reply(Message::text("a😀b")),
        reply_anchor: None,
        edit_target: None,
    };
    let parts = limits.prepare(&intent).unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].body, DeliveryBody::Reply(Message::text("a😀")));
    assert_eq!(parts[1].body, DeliveryBody::Reply(Message::text("b")));
    offer["len_unit"] = json!("chars");
    assert_eq!(
        wire::negotiate(&offer)
            .unwrap()
            .prepare(&intent)
            .unwrap()
            .len(),
        1
    );
    // A newline after a full part must not reject the whole reply.
    intent.body = DeliveryBody::Reply(Message::text("a😀\n"));
    let parts = limits.prepare(&intent).unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].body, DeliveryBody::Reply(Message::text("a😀")));
    intent.body = DeliveryBody::Reply(Message::text("  \n  "));
    assert!(limits.prepare(&intent).is_err());
    intent.body = DeliveryBody::Reply(Message::text("abc   xyz"));
    let parts = limits.prepare(&intent).unwrap();
    assert_eq!(parts.len(), 2);
    assert_eq!(parts[0].body, DeliveryBody::Reply(Message::text("abc")));
    assert_eq!(parts[1].body, DeliveryBody::Reply(Message::text("xyz")));

    intent.body = DeliveryBody::Reply(Message::text("abc".repeat(128)));
    assert_eq!(limits.prepare(&intent).unwrap().len(), 128);
    intent.body = DeliveryBody::Reply(Message::text("abc".repeat(129)));
    assert!(limits.prepare(&intent).is_err());
    intent.body = DeliveryBody::Reply(Message::text("a😀b"));

    for (kind, chat, thread) in [
        (RoomKind::Group, "42", None),
        (RoomKind::Direct, "-42", None),
        (RoomKind::Direct, "42", Some("7".into())),
        (RoomKind::Direct, "42:7", None),
    ] {
        intent.room = Room {
            kind,
            chat: chat.into(),
            thread,
        };
        assert!(limits.prepare(&intent).is_err());
    }
}

#[test]
fn only_unambiguous_success_with_a_receipt_is_confirmed() {
    for result in [
        json!({}),
        json!({"success":true}),
        json!({"success":true,"message_id":""}),
        json!({"success":false,"ambiguous":true}),
        json!({"success":false,"message_id":"71"}),
        json!({"success":false,"message_id":71,"ambiguous":false}),
        json!({"success":true,"ambiguous":true,"message_id":"71"}),
    ] {
        assert_eq!(wire::delivery(&result), DeliveryResult::Uncertain);
    }
    assert_eq!(
        wire::delivery(&json!({"success":false})),
        DeliveryResult::Rejected
    );
    assert_eq!(
        wire::delivery(&json!({"success":false,"message_id":null})),
        DeliveryResult::Rejected
    );
    assert_eq!(
        wire::delivery(&json!({"success":true,"message_id":"71"})),
        DeliveryResult::Confirmed {
            receipt: "71".into(),
            editable_message: None
        }
    );
}

async fn socket_pair() -> (
    wire::Socket,
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
) {
    use tokio_tungstenite::{accept_async, connect_async};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/relay", listener.local_addr().unwrap());
    let (client, peer) = tokio::join!(connect_async(url), async {
        let (tcp, _) = listener.accept().await.unwrap();
        accept_async(tcp).await.unwrap()
    });
    (client.unwrap().0, peer)
}

#[tokio::test]
async fn socket_limits_count_serialized_bytes_and_skip_control_frames() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsFrame;

    let (mut socket, mut peer) = socket_pair().await;
    const LIMIT: usize = 262_144;
    // JSON quotes are part of the payload.
    let full = json!("x".repeat(LIMIT - 2));
    let (_, received) = tokio::join!(
        async { wire::write(&mut socket, full).await.unwrap() },
        timeout(WAIT, peer.next())
    );
    assert_eq!(received.unwrap().unwrap().unwrap().len(), LIMIT);
    assert_eq!(
        wire::write(&mut socket, json!("x".repeat(LIMIT - 1))).await,
        Err(ConnectionFailure::Configuration)
    );
    peer.send(WsFrame::Ping(Default::default())).await.unwrap();
    peer.send(WsFrame::Pong(Default::default())).await.unwrap();
    peer.send(WsFrame::Text("{}".into())).await.unwrap();
    assert_eq!(
        timeout(WAIT, wire::next(&mut socket))
            .await
            .unwrap()
            .unwrap(),
        json!({})
    );
    peer.send(WsFrame::Binary(Default::default()))
        .await
        .unwrap();
    assert_eq!(
        wire::next(&mut socket).await,
        Err(ConnectionFailure::Configuration)
    );
}

#[tokio::test]
async fn a_normal_close_reconnects_instead_of_revoking_the_enrollment() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::{
        Message as WsFrame,
        protocol::{CloseFrame, frame::coding::CloseCode},
    };
    let (mut socket, mut peer) = socket_pair().await;
    peer.send(WsFrame::Close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "restart".into(),
    })))
    .await
    .unwrap();
    assert_eq!(
        wire::next(&mut socket).await,
        Err(ConnectionFailure::Retryable)
    );
}

#[tokio::test]
async fn a_silent_socket_is_probed_and_a_missing_pong_reconnects() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message as WsFrame;
    let (mut socket, mut peer) = socket_pair().await;
    let (liveness, ()) = tokio::join!(wire::read_frame(&mut socket, Duration::ZERO, WAIT), async {
        let probe = timeout(WAIT, peer.next()).await.unwrap().unwrap().unwrap();
        assert!(matches!(probe, WsFrame::Ping(_)));
        // Tungstenite queues the matching pong when it receives a ping.
        peer.flush().await.unwrap();
    });
    assert!(matches!(liveness, Ok(WsFrame::Pong(_))));
    // Keep the TCP connection open without reading or flushing a second ping.
    let result = wire::read_frame(&mut socket, Duration::ZERO, Duration::from_millis(50)).await;
    assert!(matches!(result, Err(ConnectionFailure::Retryable)));
    assert!(matches!(
        timeout(WAIT, peer.next()).await.unwrap(),
        Some(Ok(WsFrame::Ping(_)))
    ));
}

#[test]
fn outbound_user_id_comes_only_from_a_verified_private_direct_destination() {
    let limits = wire::negotiate(&descriptor()).unwrap();
    let attempt = |kind, chat: &str, thread: Option<&str>| SendAttempt {
        delivery_id: "delivery".into(),
        part: 0,
        attempt: 1,
        reply_anchor: None,
        payload: DeliveryPart {
            room: Room {
                kind,
                chat: chat.into(),
                thread: thread.map(str::to_owned),
            },
            body: DeliveryBody::Reply(Message::text("hello")),
            effect: Default::default(),
            edit_target: None,
        },
        effect: ResolvedEffect {
            retransmission: false,
            transport: None,
            dependencies: vec![],
            marker: None,
            recipients: BTreeSet::new(),
        },
    };
    let direct = limits.outbound(&attempt(RoomKind::Direct, "42", None), "12345", "req").unwrap();
    assert_eq!(direct["action"]["chat_id"], "42");
    assert_eq!(direct["action"]["metadata"]["user_id"], "42");
    for (kind, chat, thread) in [
        (RoomKind::Group, "42", None),
        (RoomKind::Group, "-100", None),
        (RoomKind::Direct, "-42", None),
        (RoomKind::Direct, "42", Some("7")),
        (RoomKind::Direct, "42:7", None),
        (RoomKind::Direct, "0", None),
    ] {
        assert!(
            limits
                .outbound(&attempt(kind, chat, thread), "12345", "req")
                .is_none(),
            "{kind:?} {chat} {thread:?}"
        );
    }
}

#[tokio::test]
async fn close_frames_keep_their_code_for_reconnect_pacing() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::{
        Message as WsFrame,
        protocol::{CloseFrame, frame::coding::CloseCode},
    };
    for (code, expected) in [
        (1000u16, ConnectionFailure::Retryable),
        (1012, ConnectionFailure::Retryable),
        (1013, ConnectionFailure::Retryable),
        (4401, ConnectionFailure::Credentials),
    ] {
        let (mut socket, mut peer) = socket_pair().await;
        peer.send(WsFrame::Close(Some(CloseFrame {
            code: CloseCode::from(code),
            reason: "test".into(),
        })))
        .await
        .unwrap();
        let ended = wire::next_ended(&mut socket).await.unwrap_err();
        assert_eq!(ended.failure, expected, "{code}");
        assert_eq!(ended.close, Some(code), "{code}");
    }
    let (mut socket, mut peer) = socket_pair().await;
    peer.send(WsFrame::Close(None)).await.unwrap();
    let ended = wire::next_ended(&mut socket).await.unwrap_err();
    assert_eq!(ended.failure, ConnectionFailure::Retryable);
    assert_eq!(ended.close, None);
    let (mut socket, mut peer) = socket_pair().await;
    peer.send(WsFrame::Text("{".into())).await.unwrap();
    let ended = wire::next_ended(&mut socket).await.unwrap_err();
    assert_eq!(ended.failure, ConnectionFailure::Configuration);
    assert_eq!(ended.close, None);
    assert_eq!(
        wire::Closed::from(ConnectionFailure::Credentials).close,
        None
    );
}

#[tokio::test]
async fn a_grant_issued_for_another_identity_is_refused_before_dialing() {
    let mut server = Connector::new().await;
    let id = server.identity("alpha");
    let grant = id.enroll("owner-access", "once-alpha").await.unwrap();
    let mut changed = id.clone();
    changed.tenant = "other".into();
    let denied = Factory::new(changed)
        .connect_enrolled(grant, CancellationToken::new())
        .await;
    assert!(matches!(denied, Err(ConnectionFailure::Credentials)));
    assert!(server.sessions.try_recv().is_err());
}

#[tokio::test]
async fn cancellation_during_a_held_handshake_stops_without_a_descriptor() {
    let mut server = Connector::new().await;
    let id = server.identity("alpha");
    let grant = id.enroll("owner-access", "once-alpha").await.unwrap();
    let hold = Arc::new(Notify::new());
    server.script("alpha", vec![Step::Hold(hold.clone())]);
    let cancel = CancellationToken::new();
    let factory = Factory::new(id);
    let stop = cancel.clone();
    let task = tokio::spawn(async move { factory.connect_enrolled(grant, stop).await });
    assert_eq!(server.arrival_id().await, "alpha");
    cancel.cancel();
    let result = timeout(WAIT, task).await.unwrap().unwrap();
    assert!(matches!(result, Err(ConnectionFailure::Stopped)));
    hold.notify_one();
}
