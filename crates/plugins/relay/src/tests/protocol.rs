use super::*;
use mercury_gateway_core::messaging::{
    DeliveryBody, DeliveryIntent, DeliveryResult, Message, Room, RoomKind,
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
    let rejected = server
        .identity("bravo")
        .connect_enrolled(grant.clone(), CancellationToken::new())
        .await;
    assert!(matches!(rejected, Err(ConnectionFailure::Credentials)));
    assert!(server.sessions.try_recv().is_err());
    let factory = id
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
        id.connect_enrolled(forged, CancellationToken::new()).await,
        Err(ConnectionFailure::Credentials)
    ));
    let cancelled = CancellationToken::new();
    cancelled.cancel();
    assert!(matches!(
        id.connect_enrolled(grant, cancelled).await,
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
    for label in ["unsupported", "misrouted"] {
        let id = server.identity(label);
        let grant = id
            .enroll("owner-access", &format!("once-{label}"))
            .await
            .unwrap();
        assert!(matches!(
            id.connect_enrolled(grant, CancellationToken::new()).await,
            Err(ConnectionFailure::Configuration)
        ));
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
        second
            .connect_enrolled(grant.clone(), CancellationToken::new())
            .await,
        Err(ConnectionFailure::Credentials)
    ));
    let left = first
        .connect_enrolled(grant, CancellationToken::new())
        .await
        .unwrap();
    let right = second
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
        ("message_id", json!(null)),
    ] {
        let mut invalid = frame.clone();
        invalid["event"][key] = value;
        assert!(wire::inbound(&invalid, &id).is_none(), "{key}");
    }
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
        json!({"success":true,"ambiguous":true,"message_id":"71"}),
    ] {
        assert_eq!(wire::delivery(&result), DeliveryResult::Uncertain);
    }
    assert_eq!(
        wire::delivery(&json!({"success":false})),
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

#[tokio::test]
async fn a_silent_socket_is_probed_and_a_missing_pong_reconnects() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{accept_async, connect_async, tungstenite::Message as WsFrame};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}/relay", listener.local_addr().unwrap());
    let (client, mut peer) = tokio::join!(connect_async(url), async {
        let (tcp, _) = listener.accept().await.unwrap();
        accept_async(tcp).await.unwrap()
    });
    let (mut socket, _) = client.unwrap();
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
