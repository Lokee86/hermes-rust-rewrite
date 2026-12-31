use super::*;

#[test]
fn slash_commands_parse_only_explicit_commands() {
    assert_eq!(parse_command("/status"), Some(GatewayCommand::Status));
    assert_eq!(parse_command("/new"), Some(GatewayCommand::Reset));
    assert_eq!(parse_command("/model"), Some(GatewayCommand::ModelPicker));
    assert_eq!(
        parse_command("/model gpt-test"),
        Some(GatewayCommand::SelectModel {
            model: "gpt-test".into()
        })
    );
    assert_eq!(
        parse_command("/skill demo hello world"),
        Some(GatewayCommand::UseSkill {
            skill: "demo".into(),
            input: "hello world".into()
        })
    );
    assert!(parse_command("/unknown").is_none());
    assert!(parse_command("hello").is_none());
    assert!(parse_command("/bg").is_none());
}

#[test]
fn file_statuses_fail_closed() {
    assert!(terminal_failed("rcvAborted"));
    assert!(terminal_failed("rcvCancelled"));
    assert!(terminal_failed("rcvError"));
    assert!(!terminal_failed("rcvInvitation"));
    assert!(!terminal_failed("rcvComplete"));
}

#[test]
fn appended_text_is_newline_separated() {
    let mut text = String::new();
    append_text(&mut text, "one");
    assert_eq!(text, "one");
    append_text(&mut text, "two");
    assert_eq!(
        text,
        "one
two"
    );
}

#[test]
fn audio_extensions_are_voice() {
    assert!(audio_name("note.ogg"));
    assert!(audio_name("clip.m4a"));
    assert!(!audio_name("doc.pdf"));
}

#[test]
fn direct_routes_reject_non_positive_contacts() {
    let item = json!({"chatDir": {"type": "directRcv"}});
    let info = json!({"type": "direct", "contact": {"contactId": 0}});
    assert!(incoming_route(&info, &item).is_none());
    let info = json!({"type": "direct", "contact": {"contactId": 5}});
    assert!(incoming_route(&info, &item).is_some());
}

#[test]
fn group_routes_require_a_bot_mention_key() {
    let info =
        json!({"type": "group", "groupInfo": {"groupId": 7, "membership": {"memberId": "bot-1"}}});
    let dir = json!({"type": "groupRcv", "groupMember": {"memberId": "m-2"}});
    let mut item = json!({"chatDir": dir, "mentions": {"bot-1": {}}});
    let (_, _, mentioned) = incoming_route(&info, &item).unwrap();
    assert!(mentioned);
    item["mentions"] = json!({});
    let (_, _, mentioned) = incoming_route(&info, &item).unwrap();
    assert!(!mentioned);
}

#[test]
fn group_quotes_parse_the_member_author() {
    let room = Room {
        kind: RoomKind::Group,
        chat: "7".into(),
        thread: None,
    };
    let item = json!({"quotedItem": {
        "itemId": 3,
        "content": {"msgContent": {"text": "orig"}},
        "chatDir": {"type": "groupRcv", "groupMember": {"memberId": "m-9"}}
    }});
    let quote = parse_quote(&item, &room).expect("quote");
    assert_eq!(quote.item_id, 3);
    assert!(matches!(quote.author, QuoteAuthor::Sender(id) if id == "m-9"));
}

#[test]
fn disposition_names_cover_every_outcome() {
    assert_eq!(disposition_state(Disposition::Accepted), "done");
    assert_eq!(disposition_state(Disposition::Coalesced), "done");
    assert_eq!(disposition_state(Disposition::Deferred), "deferred");
    assert_eq!(disposition_state(Disposition::Forbidden), "refused");
}

#[test]
fn slash_bg_requires_an_argument() {
    assert_eq!(
        parse_command("/bg hello"),
        Some(GatewayCommand::Background {
            text: "hello".into()
        })
    );
}

#[test]
fn group_ids_must_be_positive() {
    let resp = json!({"group": {"groupId": 7}});
    assert_eq!(group_id_of(&resp), Some(7));
    let resp = json!({"group": {"groupId": 0}});
    assert_eq!(group_id_of(&resp), None);
}

#[test]
fn contact_events_extract_id_and_name() {
    let resp = json!({"contact": {"contactId": 5, "localDisplayName": "alice"}});
    assert_eq!(contact_from_event(&resp), Some((5, "alice".into())));
}

#[test]
fn nested_item_ids_must_be_positive() {
    let resp = json!({"chatItem": {"chatItem": {"meta": {"itemId": 3}}}});
    assert_eq!(nested_item_id(&resp), Some(3));
    let resp = json!({"chatItem": {"meta": {"itemId": 0}}});
    assert_eq!(nested_item_id(&resp), None);
}

fn effect_row(kind: &str) -> state::EffectRow {
    state::EffectRow {
        binding: "tag".to_owned(),
        delivery: "d1".to_owned(),
        part: 0,
        attempt: 0,
        kind: kind.to_owned(),
        room: Room {
            kind: RoomKind::Direct,
            chat: "7".to_owned(),
            thread: None,
        },
        text: "hello".to_owned(),
        file_name: None,
        file_size: None,
        anchor: 10,
        state: "pending".to_owned(),
        receipt: None,
        file_state: None,
        file_path: None,
    }
}

#[test]
fn receipt_candidates_match_kind_room_and_anchor() {
    let effect = effect_row("text");
    let item = |id: i64, kind: &str, text: &str| {
        json!({
            "meta": {"itemId": id},
            "chatDir": {"type": "directSnd"},
            "content": {"type": "sndMsgContent",
                "msgContent": {"type": kind, "text": text}},
        })
    };
    let response = json!({
        "chat": {
            "chatInfo": {"type": "direct", "contact": {"contactId": 7}},
            "chatItems": [item(9, "text", "hello"), item(11, "text", "hello")],
        },
    });
    assert_eq!(receipt_candidates(&response, &effect), vec![11]);

    let file_effect = state::EffectRow {
        kind: "file".to_owned(),
        file_name: Some("a.png".to_owned()),
        ..effect_row("file")
    };
    let file_item = json!({
        "meta": {"itemId": 12},
        "chatDir": {"type": "directSnd"},
        "content": {"type": "sndMsgContent",
            "msgContent": {"type": "file", "text": "hello"}},
        "file": {"fileName": "a.png"},
    });
    let response = json!({
        "chat": {
            "chatInfo": {"type": "direct", "contact": {"contactId": 7}},
            "chatItems": [item(13, "text", "a.png"), file_item],
        },
    });
    assert_eq!(receipt_candidates(&response, &file_effect), vec![12]);
}
#[test]
fn appended_text_stops_at_the_gateway_limit() {
    let mut text = "x".repeat(GATEWAY_MAX_TEXT);
    append_text(&mut text, "more");
    assert_eq!(text.len(), GATEWAY_MAX_TEXT);

    let mut text = "x".repeat(GATEWAY_MAX_TEXT - 3);
    append_text(&mut text, "abcdef");
    assert_eq!(text.len(), GATEWAY_MAX_TEXT);
    assert!(text.ends_with("\nab"), "{text:?}");
}

#[test]
fn voice_detection_uses_type_or_audio_extension() {
    assert!(is_voice("voice", "clip.bin"));
    assert!(!is_voice("file", "clip.bin"));
    assert!(is_voice("file", "clip.ogg"));
    assert!(audio_name("note.wav"));
    assert!(!audio_name("note.txt"));
}

#[test]
fn event_user_matching_requires_every_binding_field() {
    let binding = Binding {
        user_id: 1,
        user_contact_id: 100,
        agent_user_id: 200,
        profile_id: 300,
        tag: "tag".into(),
        account: "account".into(),
        installation: "installation".into(),
    };
    let user = json!({"userId": 1, "userContactId": 100, "agentUserId": 200,
        "profile": {"profileId": 300}});
    assert!(daemon::event_user_matches(&json!({"user": user}), &binding));
    let mut other = user.clone();
    other["userContactId"] = json!(101);
    assert!(!daemon::event_user_matches(
        &json!({"user": other}),
        &binding
    ));
}

#[test]
fn file_labels_come_from_local_display_names() {
    let contact = json!({"contactId": 5, "localDisplayName": "alice",
        "profile": {"displayName": "Alice"}});
    assert_eq!(file_label(&contact, "profile"), "alice");
    let contact = json!({"contactId": 5, "profile": {"displayName": "Alice"}});
    assert_eq!(file_label(&contact, "profile"), "Alice");
}

#[test]
fn group_routes_require_positive_ids_and_named_members() {
    let info = json!({"type": "group",
        "groupInfo": {"groupId": 0, "membership": {"memberId": "bot-1"}}});
    let dir = json!({"type": "groupRcv", "groupMember": {"memberId": "m-2"}});
    let item = json!({"chatDir": dir, "mentions": {}});
    assert!(incoming_route(&info, &item).is_none());

    let info = json!({"type": "group",
        "groupInfo": {"groupId": 7, "membership": {"memberId": "bot-1"}}});
    let item = json!({"chatDir": {"type": "groupRcv", "groupMember": {"memberId": ""}},
        "mentions": {}});
    assert!(incoming_route(&info, &item).is_none());

    // An unrelated mention key does not count as addressing the bot.
    let item = json!({"chatDir": {"type": "groupRcv", "groupMember": {"memberId": "m-2"}},
        "mentions": {"someone-else": {}}});
    let (_, _, mentioned) = incoming_route(&info, &item).unwrap();
    assert!(!mentioned);

    // Without a bot member key, mentions never count.
    let info = json!({"type": "group", "groupInfo": {"groupId": 7, "membership": {}}});
    let item = json!({"chatDir": {"type": "groupRcv", "groupMember": {"memberId": "m-2"}},
        "mentions": {"bot-1": {}}});
    let (_, _, mentioned) = incoming_route(&info, &item).unwrap();
    assert!(!mentioned);
}

#[test]
fn quoted_items_require_positive_ids_and_known_authors() {
    let room = Room {
        kind: RoomKind::Group,
        chat: "7".into(),
        thread: None,
    };
    let item = json!({"quotedItem": {
        "itemId": 0,
        "content": {"text": "orig"},
        "chatDir": {"type": "groupRcv", "groupMember": {"memberId": "m-9"}}
    }});
    assert!(parse_quote(&item, &room).is_none());

    // A directRcv quote on a group room has no sender to attribute.
    let item = json!({"quotedItem": {
        "itemId": 3,
        "content": {"text": "orig"},
        "chatDir": {"type": "directRcv"}
    }});
    let quote = parse_quote(&item, &room).expect("quote");
    assert!(matches!(quote.author, QuoteAuthor::Unknown));

    // Outbound quotes belong to the connection.
    let item = json!({"quotedItem": {
        "itemId": 3,
        "content": {"text": "orig"},
        "chatDir": {"type": "groupSnd"}
    }});
    let quote = parse_quote(&item, &room).expect("quote");
    assert!(matches!(quote.author, QuoteAuthor::Connection));

    // A group quote without a member id is unverified.
    let item = json!({"quotedItem": {
        "itemId": 3,
        "content": {"text": "orig"},
        "chatDir": {"type": "groupRcv", "groupMember": {"memberId": ""}}
    }});
    let quote = parse_quote(&item, &room).expect("quote");
    assert!(matches!(quote.author, QuoteAuthor::Unknown));
}

#[test]
fn items_require_positive_ids_and_clean_paths() {
    let base = json!({
        "chatInfo": {"type": "direct", "contact": {"contactId": 7}},
        "chatItem": {
            "chatDir": {"type": "directRcv"},
            "meta": {"itemId": 9, "itemTs": "2026-12-29T00:00:00Z"},
            "content": {"type": "rcvMsgContent",
                "msgContent": {"type": "text", "text": "hi"}},
        }
    });
    let binding = Binding {
        user_id: 1,
        user_contact_id: 100,
        agent_user_id: 200,
        profile_id: 300,
        tag: "tag".into(),
        account: "account".into(),
        installation: "installation".into(),
    };
    assert!(parse_item(&base, &binding).is_some());

    let mut zero = base.clone();
    zero["chatItem"]["meta"]["itemId"] = json!(0);
    assert!(parse_item(&zero, &binding).is_none());

    let mut bad_file = base.clone();
    bad_file["chatItem"]["file"] = json!({"fileId": 0, "fileName": "a.txt"});
    assert!(parse_item(&bad_file, &binding).is_none());

    let mut empty_path = base.clone();
    empty_path["chatItem"]["file"] = json!({
        "fileId": 3, "fileName": "a.txt",
        "fileSource": {"filePath": ""},
        "fileStatus": {"type": "rcvComplete"}
    });
    let parsed = parse_item(&empty_path, &binding).expect("item");
    assert_eq!(parsed.file.expect("file").file_path, None);
}

#[test]
fn max_item_id_scans_the_page() {
    let response = json!({"chat": {"chatItems": [
        {"meta": {"itemId": 4}},
        {"meta": {"itemId": 9}},
        {"meta": {"itemId": 7}}
    ]}});
    assert_eq!(max_item_id(&response), Some(9));
    assert_eq!(max_item_id(&json!({"chat": {"chatItems": []}})), None);
    assert_eq!(max_item_id(&json!({"chat": {}})), None);
}

#[test]
fn slash_commands_cover_every_control_verb() {
    assert_eq!(parse_command("/queue"), Some(GatewayCommand::Queue));
    assert_eq!(parse_command("/history"), Some(GatewayCommand::History));
    assert_eq!(parse_command("/set-home"), Some(GatewayCommand::SetHome));
    assert_eq!(
        parse_command("/mute always"),
        Some(GatewayCommand::Mute {
            change: MuteChange::parse("always")
        })
    );
    assert_eq!(
        parse_command("/voice off"),
        Some(GatewayCommand::SpokenReplies {
            change: SpokenReplyChange::Set(SpokenReplyMode::Off)
        })
    );
    assert_eq!(
        parse_command("/voice on"),
        Some(GatewayCommand::SpokenReplies {
            change: SpokenReplyChange::Set(SpokenReplyMode::Always)
        })
    );
    assert_eq!(
        parse_command("/voice notes"),
        Some(GatewayCommand::SpokenReplies {
            change: SpokenReplyChange::Set(SpokenReplyMode::VoiceNotes)
        })
    );
    assert_eq!(
        parse_command("/voice"),
        Some(GatewayCommand::SpokenReplies {
            change: SpokenReplyChange::Status
        })
    );
}

#[test]
fn prompt_responses_map_each_verb() {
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
    assert!(matches!(
        prompt_response("clarify", "what field?"),
        Some(Response::Clarify(text)) if text == "what field?"
    ));
    assert!(prompt_response("clarify", "").is_none());
    assert!(prompt_response("anything", "").is_none());
}

#[test]
fn receipt_candidates_require_full_content_match() {
    let mut effect = effect_row("text");
    effect.room = Room {
        kind: RoomKind::Direct,
        chat: "7".into(),
        thread: None,
    };
    effect.text = "wanted".to_owned();
    let item = |id: i64, kind: &str, text: &str| {
        json!({
            "meta": {"itemId": id},
            "chatDir": {"type": "directSnd"},
            "content": {"type": "sndMsgContent",
                "msgContent": {"type": kind, "text": text}},
        })
    };
    let response = |items: Vec<Value>| {
        json!({
            "chat": {
                "chatInfo": {"type": "direct", "contact": {"contactId": 7}},
                "chatItems": items,
            },
        })
    };
    // Type matches but text differs: not a receipt.
    assert!(receipt_candidates(&response(vec![item(42, "text", "other")]), &effect).is_empty());
    // Text matches but type differs: not a receipt.
    let mut typed = item(42, "file", "wanted");
    typed["file"] = json!({"fileName": "x.bin"});
    assert!(receipt_candidates(&response(vec![typed]), &effect).is_empty());
    // Full match: the item id is a candidate.
    assert_eq!(
        receipt_candidates(&response(vec![item(42, "text", "wanted")]), &effect),
        vec![42]
    );
    // File effects need name and caption equality.
    let mut file_effect = effect.clone();
    file_effect.kind = "file".to_owned();
    file_effect.file_name = Some("want.bin".into());
    let file = |text: &str, name: &str| {
        let mut it = item(43, "file", text);
        it["file"] = json!({"fileName": name});
        it
    };
    assert!(
        receipt_candidates(&response(vec![file("wanted", "other.bin")]), &file_effect).is_empty()
    );
    assert!(
        receipt_candidates(&response(vec![file("other", "want.bin")]), &file_effect).is_empty()
    );
    assert_eq!(
        receipt_candidates(&response(vec![file("wanted", "want.bin")]), &file_effect),
        vec![43]
    );
}
