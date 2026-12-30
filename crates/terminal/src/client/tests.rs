use super::*;
use crate::bridge;

#[tokio::test]
async fn disconnected_session_commands_do_not_fall_back_to_other_operations() {
    let c = disconnected();
    assert!(
        crate::recovery::slash(&c, None, "/diff all")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        crate::recovery::shell(std::path::Path::new("."), None, None)
            .await
            .is_err()
    );
    let err = crate::reports::slash(&c, "/curator pause")
        .await
        .unwrap_err();
    assert!(
        err.downcast_ref::<mercury_gateway::client::ClientError>()
            .is_some()
    );
    for (current, command) in [
        (None, "/resume"),
        (Some("chat"), "/branch"),
        (Some("chat"), "/fork"),
    ] {
        let err = crate::sessions::change(&c, current, command, "title")
            .await
            .unwrap_err();
        assert!(
            err.downcast_ref::<mercury_gateway::client::ClientError>()
                .is_some(),
            "{err}"
        );
    }
}

fn disconnected() -> Connection {
    let client = GatewayClient::new(ClientOptions::default());
    Connection {
        model: None,
        messages: client.subscribe(),
        client,
    }
}

#[test]
fn resuming_does_not_replay_hidden_text_or_adopt_unstarted_turns() {
    let mut chat = active();
    let mut snapshot = json!({"session_id":"chat-1","running":true, "execution_generation":4,
    "messages":[{"role":"assistant","display_kind":"hidden","text":"internal"}],
    "pending":[
        {"status":"queued","execution_generation":4,"admission_id":"queued"},
        {"status":"started","execution_generation":3,"admission_id":"old"},
        {"status":"started","execution_generation":4,"admission_id":"new"}
    ]});
    assert!(Session::snapshot(&snapshot).unwrap().streamed.is_empty());
    assert_eq!(adopt_snapshot(&mut chat, &snapshot), None);
    assert_eq!(chat.admission.as_deref(), Some("new"));
    snapshot["messages"] = json!([{"role":"user","text":"prompt"}]);
    assert_eq!(adopt_snapshot(&mut chat, &snapshot), None);
    assert!(chat.streamed.is_empty());
    assert_eq!(utf16_skip("ab", 2), Some(2));
    assert_eq!(utf16_skip("ab", 3), None);
}

#[test]
fn shortcuts_and_image_formats_are_unambiguous() {
    assert_eq!(canonical_command("/q"), "/queue");
    assert_eq!(canonical_command("/?"), "/help");
    assert_eq!(canonical_command("/quit"), "/quit");
    for (name, mime) in [
        ("a.GIF", "image/gif"),
        ("b.png", "image/png"),
        ("c.jpg", "image/jpeg"),
        ("d.webp", "image/webp"),
    ] {
        assert_eq!(image_type(name).unwrap(), mime);
    }
    assert!(image_type("a.gif.txt").is_err());
}

#[tokio::test]
async fn local_actions_do_not_succeed_on_a_disconnected_gateway() {
    let c = disconnected();
    let (_, b) = bridge::pair("default".into(), None);
    let mut chat = active();
    for cmd in [
        "/history",
        "/copy",
        "/save invalid",
        "/copy 1",
        "/reload skills",
        "/agents",
        "/resume",
        "/sessions",
        "/debug",
        "/rollback",
        "/diff session",
        "/curator",
    ] {
        assert!(local_output(&c, Some(&chat), cmd).await.is_err(), "{cmd}");
    }
    assert_ne!(
        crate::banner::Info::load(&c).await,
        crate::banner::Info::default()
    );
    assert!(resync(&c, &mut chat, &b).await.is_err());
    assert!(edit_history(&c, &mut None, &b, "/undo", "").await.is_err());
    assert!(image_command(&c, &mut chat, "clear").await.is_err());
    chat.running = false;
    assert_eq!(
        image_command(&c, &mut chat, "clear").await.unwrap(),
        "Cleared pending images"
    );
    let mut session = Some(chat);
    for cmd in ["/btw", "/image"] {
        assert!(
            ancillary(&c, &mut session, &b, cmd)
                .await
                .unwrap_err()
                .to_string()
                .contains("Usage")
        );
    }
    assert!(
        !ancillary(&c, &mut session, &b, "/queue later")
            .await
            .unwrap()
    );
    assert!(
        !ancillary(&c, &mut Some(active()), &b, "/help")
            .await
            .unwrap()
    );
    assert!(
        ancillary(&c, &mut Some(active()), &b, "/queue later")
            .await
            .is_err()
    );
    for cmd in ["/diff session", "/rollback list"] {
        assert!(crate::recovery::slash(&c, None, cmd).await.is_err());
    }
    assert!(!ancillary(&c, &mut session, &b, "/help").await.unwrap());
    assert!(
        received(Err(RecvError::Closed), &c, None, &b)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn output_only_affects_the_matching_turn_and_question() {
    let c = disconnected();
    let (mut ui, b) = bridge::pair("default".into(), None);
    let mut chat = active();
    chat.questions = vec!["q1".into(), "q2".into()];
    for kind in [
        "message.delta",
        "message.correction",
        "message.complete",
        "message.interim",
    ] {
        session_event(
            &json!({"type":kind,"admission_id":"other","payload":{"text":"unrelated"}}),
            &c,
            &mut chat,
            &b,
        )
        .await
        .unwrap();
    }
    assert!(ui.events.try_recv().is_err());
    for (kind, payload) in [
        (
            "btw.complete",
            json!({"task_id":"q2","question":"where","text":"here"}),
        ),
        ("tool.start", json!({"name":"read"})),
        ("message.error", json!({"message":"offline"})),
        ("message.delta", json!({"segment":0,"text":"prefix"})),
        ("message.delta", json!({"segment":1,"text":"suffix"})),
        ("message.correction", json!({"segment":1,"text":"steer"})),
    ] {
        session_event(
            &json!({"type":kind,"admission_id":"current","payload":payload}),
            &c,
            &mut chat,
            &b,
        )
        .await
        .unwrap();
    }
    assert_eq!(chat.questions, ["q1"]);
    assert_eq!(chat.segment, Some(2));
    assert!(chat.streamed.is_empty());
    for expected in [
        Event::Notice("↳ where\nhere".into()),
        Event::Status("Running read".into()),
        Event::Error("offline".into()),
        Event::Delta("prefix".into()),
        Event::Delta("\n\n".into()),
        Event::Delta("suffix".into()),
        Event::user_history("steer"),
        Event::Busy(true),
        Event::Status("The active turn received a steer".into()),
    ] {
        assert_eq!(ui.events.try_recv().unwrap(), expected);
    }
    assert!(session_event(&json!({"type":"message.complete","admission_id":"current","payload":{"status":"complete"}}),&c,&mut chat,&b).await.is_err());
    assert!(!chat.running);
}

#[tokio::test]
async fn the_next_frame_is_delivered_once_and_only_gaps_require_a_snapshot() {
    let c = disconnected();
    let (mut ui, b) = bridge::pair("default".into(), None);
    let mut chat = active();
    let frame = json!({"session_id":"chat-1","replay_epoch":"epoch-1","seq":11,
        "admission_id":"current","type":"message.delta","payload":{"text":"hello","offset":0}});
    for _ in 0..2 {
        received(
            Ok(ClientMessage::Event(frame.clone())),
            &c,
            Some(&mut chat),
            &b,
        )
        .await
        .unwrap();
    }
    assert_eq!(chat.sequence, 11);
    assert_eq!(ui.events.try_recv().unwrap(), Event::Delta("hello".into()));
    assert!(ui.events.try_recv().is_err());
    let gap = ClientMessage::Event(json!({"session_id":"chat-1","type":"session.replay_gap"}));
    for message in [Ok(gap), Err(RecvError::Lagged(2))] {
        assert!(received(message, &c, Some(&mut chat), &b).await.is_err());
    }
    assert_eq!(chat.sequence, 11);
    assert!(ui.events.try_recv().is_err());
}

#[test]
fn refreshing_requests_reports_the_current_busy_state() {
    let (mut ui, b) = bridge::pair("default".into(), None);
    for running in [true, false] {
        publish_requests(&b, &json!({"running":running}));
        assert_eq!(ui.events.try_recv().unwrap(), Event::Requests(vec![]));
        assert_eq!(ui.events.try_recv().unwrap(), Event::Busy(running));
    }
}

#[tokio::test]
async fn only_active_sessions_refresh_their_receipt() {
    let c = disconnected();
    let (_, b) = bridge::pair("default".into(), None);
    let mut chat = active();
    for kind in ["request.open", "session.info"] {
        assert!(
            session_status(kind, &Value::Null, &c, &mut chat, &b)
                .await
                .is_err()
        );
    }
    chat.running = false;
    session_status("session.info", &Value::Null, &c, &mut chat, &b)
        .await
        .unwrap();
}

#[test]
fn snapshot_notices_work_for_either_kind_of_pending_request() {
    for pending in [json!({"pending_approval":{}}), json!({"prompts":[{}]})] {
        let (mut ui, b) = bridge::pair("default".into(), None);
        let mut snapshot = pending;
        snapshot["session_id"] = json!("a");
        snapshot["running"] = json!(true);
        assert!(resume_snapshot("b", snapshot.clone(), &b, false).is_err());
        resume_snapshot("a", snapshot, &b, false).unwrap();
        let mut found = false;
        while let Ok(event) = ui.events.try_recv() {
            if let Event::Status(text) = event {
                found |= text.contains("pending");
            }
        }
        assert!(found);
    }
    let chat = Session::snapshot(
        &json!({"session_id":"a","running":true,"messages":[{"role":"user","text":"no"}]}),
    )
    .unwrap();
    assert!(chat.streamed.is_empty());
    assert_eq!(unstreamed_text("short", "shorter"), None);
}

#[tokio::test]
async fn stale_session_events_resync_and_slash_errors_preserve_the_active_turn() {
    let c = disconnected();
    let (mut ui, b) = bridge::pair("default".into(), None);
    let mut chat = active();
    let gap =
        ClientMessage::Event(json!({"session_id":"chat-1","replay_epoch":"epoch-1","seq":12}));
    assert!(received(Ok(gap), &c, Some(&mut chat), &b).await.is_err());
    assert_eq!(chat.sequence, 10);
    assert!(
        session_status("approval.settled", &Value::Null, &c, &mut chat, &b)
            .await
            .is_err()
    );
    session_event(
        &json!({"type":"message.interim","admission_id":"current","payload":{"text":"note"}}),
        &c,
        &mut chat,
        &b,
    )
    .await
    .unwrap();
    assert_eq!(ui.events.try_recv().unwrap(), Event::Delta("note".into()));
    assert_eq!(ui.events.try_recv().unwrap(), Event::Delta("\n\n".into()));
    let mut session = Some(chat);
    command_received(Command::Slash("/btw".into()), &c, &mut session, &b)
        .await
        .unwrap();
    assert!(matches!(ui.events.try_recv().unwrap(), Event::Notice(_)));
    assert!(
        command_received(Command::Slash("/btw".into()), &c, &mut None, &b)
            .await
            .is_err()
    );
    assert!(
        local_output(&c, None, "/save")
            .await
            .unwrap()
            .unwrap()
            .contains("Usage")
    );
    assert!(crate::reports::slash(&c, "/worktree prune").await.is_err());
    for (mut session, command, creates) in [
        (None, "/help", false),
        (None, "/model", true),
        (Some(active()), "/model", false),
    ] {
        let err = run_slash(&c, &mut session, &b, command).await.unwrap_err();
        assert!(
            err.downcast_ref::<mercury_gateway::client::ClientError>()
                .is_some()
        );
        assert_eq!(
            err.to_string() == "Could not create a session",
            creates,
            "{command}: {err}"
        );
    }
}

fn active() -> Session {
    Session::snapshot(&json!({
        "session_id":"chat-1","last_sequence":10,"replay_epoch":"epoch-1",
        "running":true,"execution_generation":3,
        "pending":[
            {"admission_id":"stale","status":"started","execution_generation":2},
            {"admission_id":"current","status":"started","execution_generation":3}
        ]
    }))
    .unwrap()
}

#[test]
fn late_delta_cannot_reopen_or_duplicate_a_completed_turn() {
    let mut chat = active();
    let (mut ui, backend) = crate::bridge::pair("default".into(), None);
    let frame = json!({"admission_id":"current"});
    assert!(chat.accepts_output(&frame));
    assert!(!chat.accepts_output(&json!({"admission_id":"other"})));
    complete(
        &json!({"status":"complete","text":"done"}),
        &mut chat,
        &backend,
    );
    assert_eq!(ui.events.try_recv().unwrap(), Event::Delta("done".into()));
    assert!(!chat.accepts_output(&frame));
    assert!(!chat.accepts_output(&json!({})));
}

#[test]
fn only_an_idle_interactive_session_follows_fresh_gateway_turns() {
    let mut chat = active();
    let (mut ui, mut backend) = bridge::pair("default".into(), None);
    let next = json!({"execution_generation":4,"admission_id":"automatic"});
    backend.interactive = true;
    chat.follow_start(&next, &backend);
    assert_eq!(chat.admission.as_deref(), Some("current"));
    chat.running = false;
    chat.admission = None;
    chat.streamed = "previous".into();
    chat.segment = Some(2);
    backend.interactive = false;
    chat.follow_start(&next, &backend);
    assert!(!chat.running);
    backend.interactive = true;
    chat.follow_start(&json!({"execution_generation":3}), &backend);
    chat.follow_start(&json!({}), &backend);
    assert!(ui.events.try_recv().is_err());
    chat.follow_start(&next, &backend);
    assert_eq!(ui.events.try_recv().unwrap(), Event::Busy(true));
    assert!(chat.accepts_output(&next));
    assert!(!chat.accepts_output(&json!({"admission_id":"current"})));
    assert!(chat.streamed.is_empty() && chat.segment.is_none());
    assert_eq!(chat.generation, 4);
}

#[test]
fn resume_tracks_only_the_active_execution() {
    let session = active();
    assert_eq!(session.admission.as_deref(), Some("current"));
    assert_eq!(session.sequence, 10);
    assert_eq!(session.epoch, "epoch-1");
}

#[test]
fn following_a_live_snapshot_joins_the_reply_across_the_replay_boundary() {
    let snapshot = json!({"session_id":"chat-1","running":true,"messages":[
        {"role":"assistant","text":"Hello "},
        {"role":"user","text":"ask color"},
        {"role":"tool","text":"result"},
        {"role":"assistant","text":"private","display_kind":"hidden"},
        {"role":"assistant","text":""},
        {"role":"assistant","text":"Hello "}
    ]});
    let (mut ui, backend) = bridge::pair("default".into(), None);
    let mut chat = Session::snapshot(&snapshot).unwrap();
    chat.replay_history(&snapshot, &backend);
    assert!(!delta(
        &json!({"segment":0,"offset":0,"text":"Hello clarified "}),
        &mut chat,
        &backend
    ));
    complete(
        &json!({"status":"complete","text":"Hello clarified blue"}),
        &mut chat,
        &backend,
    );

    for expected in [
        Event::History("Mercury: Hello \n".into()),
        Event::History("You: ask color\n".into()),
        Event::History("Mercury: Hello ".into()),
        Event::Delta("clarified ".into()),
        Event::Delta("blue".into()),
        Event::Done,
        Event::Busy(false),
    ] {
        assert_eq!(ui.events.try_recv().unwrap(), expected);
    }
    assert!(ui.events.try_recv().is_err());
}

#[test]
fn following_a_finished_snapshot_closes_the_last_reply() {
    let snapshot = json!({"session_id":"chat-1","running":false,"messages":[
        {"role":"assistant","text":"Hello clarified blue"}
    ]});
    let (mut ui, backend) = bridge::pair("default".into(), None);
    let chat = Session::snapshot(&snapshot).unwrap();
    chat.replay_history(&snapshot, &backend);
    assert_eq!(
        ui.events.try_recv().unwrap(),
        Event::History("Mercury: Hello clarified blue\n".into())
    );
}

#[test]
fn completion_emits_only_the_unstreamed_suffix() {
    let (mut ui, backend) = bridge::pair("default".into(), None);
    let mut session = active();
    session.streamed = "Hello".into();
    complete(
        &json!({"status":"complete","text":"Hello Mercury"}),
        &mut session,
        &backend,
    );
    assert_eq!(
        ui.events.try_recv().unwrap(),
        Event::Delta(" Mercury".into())
    );
    assert_eq!(ui.events.try_recv().unwrap(), Event::Done);
    assert!(!session.running);
    assert!(session.admission.is_none());
}

#[test]
fn tool_narration_does_not_hide_a_nonstreaming_final_answer() {
    let (mut ui, backend) = bridge::pair("default".into(), None);
    let mut session = active();
    delta(
        &json!({"segment":0,"text":"Checking the clock."}),
        &mut session,
        &backend,
    );
    interim(
        &json!({"segment":0,"text":"Checking the clock.","already_streamed":true}),
        &mut session,
        &backend,
    );
    complete(
        &json!({"status":"complete","text":"It is noon."}),
        &mut session,
        &backend,
    );
    assert_eq!(
        ui.events.try_recv().unwrap(),
        Event::Delta("Checking the clock.".into())
    );
    assert_eq!(ui.events.try_recv().unwrap(), Event::Delta("\n\n".into()));
    assert_eq!(
        ui.events.try_recv().unwrap(),
        Event::Delta("It is noon.".into())
    );
    assert_eq!(ui.events.try_recv().unwrap(), Event::Done);
    assert_eq!(ui.events.try_recv().unwrap(), Event::Busy(false));
    assert!(ui.events.try_recv().is_err());
}

#[test]
fn failed_turn_does_not_publish_a_successful_completion() {
    let (mut ui, backend) = bridge::pair("default".into(), None);
    let mut session = active();
    complete(
        &json!({"status":"error","error":"Provider refused the request"}),
        &mut session,
        &backend,
    );
    assert_eq!(
        ui.events.try_recv().unwrap(),
        Event::Error("Provider refused the request".into())
    );
    assert_eq!(ui.events.try_recv().unwrap(), Event::Busy(false));
    assert!(ui.events.try_recv().is_err());
    assert!(!session.running);
}

#[test]
fn cancellation_preserves_the_visible_cancelled_status() {
    let (mut ui, backend) = bridge::pair("default".into(), None);
    let mut session = active();
    complete(&json!({"status":"cancelled"}), &mut session, &backend);
    assert_eq!(ui.events.try_recv().unwrap(), Event::Done);
    assert_eq!(ui.events.try_recv().unwrap(), Event::Busy(false));
    assert_eq!(
        ui.events.try_recv().unwrap(),
        Event::Status("Turn cancelled".into())
    );
}

#[test]
fn responses_require_the_exact_pending_prompt_generation_and_offered_choice() {
    let pending = json!({"approvals":[{"prompt_id":"tool-1","execution_generation":4,"choices":["deny"]}],"questions":[]});
    assert!(validate_response(&pending, "tool-1", 4, &Response::Choice("deny".into())).is_ok());
    assert!(validate_response(&pending, "tool-1", 4, &Response::Choice("once".into())).is_err());
    assert!(validate_response(&pending, "tool-1", 3, &Response::Choice("deny".into())).is_err());
    assert!(validate_response(&pending, "other", 4, &Response::Choice("deny".into())).is_err());
    assert!(validate_response(&pending, "tool-1", 4, &Response::Answer("yes".into())).is_err());
}

#[test]
fn clarification_answers_require_the_question_and_nonempty_text() {
    let pending =
        json!({"approvals":[],"questions":[{"request_id":"question-1","execution_generation":4}]});
    assert!(validate_response(&pending, "question-1", 4, &Response::Answer("blue".into())).is_ok());
    assert!(validate_response(&pending, "question-1", 4, &Response::Answer(" ".into())).is_err());
}

#[test]
fn pending_ui_respects_deny_only_offers_and_discards_unfenced_requests() {
    let snapshot = json!({"prompts":[
        {"prompt_id":"p1","execution_generation":2,"choices":["deny"]},
        {"prompt_id":"unfenced","choices":["once","deny"]}
    ],"open_requests":[{"request_id":"q1","execution_generation":2,"question":"Which color?"}]});
    let requests = requests(&snapshot);
    assert_eq!(requests.len(), 2);
    assert_eq!(
        requests[0].kind,
        RequestKind::Approval {
            allow_once: false,
            allow_deny: true
        }
    );
    assert_eq!(requests[1].kind, RequestKind::Clarification);
}

#[test]
fn a_resume_after_a_gap_prints_the_reply_the_client_never_saw() {
    let mut chat = active();
    chat.streamed = "Half a reply".into();
    let snapshot = json!({"session_id":"chat-1","last_sequence":42,"replay_epoch":"epoch-2",
        "running":true,"execution_generation":3,"messages":[
            {"role":"user","text":"hello"},
            {"role":"assistant","text":"Half a reply that finished."}
        ],"pending":[{"admission_id":"current","status":"started","execution_generation":3}]});
    assert_eq!(
        adopt_snapshot(&mut chat, &snapshot).as_deref(),
        Some(" that finished.")
    );
    assert_eq!(chat.sequence, 42);
    assert_eq!(chat.epoch, "epoch-2");
    assert_eq!(chat.admission.as_deref(), Some("current"));
    assert!(chat.running);
    assert_eq!(chat.streamed, "Half a reply that finished.");
}

#[test]
fn a_turn_that_finished_during_a_gap_still_reports_its_text() {
    let mut chat = active();
    chat.streamed = "Partial".into();
    let snapshot = json!({
        "session_id":"chat-1","last_sequence":9,"replay_epoch":"epoch-1","running":false,
        "messages":[{"role":"assistant","text":"Partial answer."}]
    });
    assert_eq!(
        adopt_snapshot(&mut chat, &snapshot).as_deref(),
        Some(" answer.")
    );
    assert!(!chat.running);
    assert!(chat.admission.is_none());
    assert_eq!(chat.streamed, "Partial answer.");
}

#[test]
fn replayed_chunks_are_not_printed_twice() {
    let (mut ui, backend) = bridge::pair("default".into(), None);
    let mut chat = active();
    chat.segment = Some(0);
    chat.streamed = "Hello world".into();
    assert!(!delta(
        &json!({"segment":0,"offset":0,"text":"Hello world"}),
        &mut chat,
        &backend
    ));
    assert!(ui.events.try_recv().is_err());
    assert!(!delta(
        &json!({"segment":0,"offset":6,"text":"world again"}),
        &mut chat,
        &backend
    ));
    assert_eq!(ui.events.try_recv().unwrap(), Event::Delta(" again".into()));
    assert_eq!(chat.streamed, "Hello world again");
}

#[test]
fn a_chunk_past_the_held_offset_asks_for_a_resync() {
    let (_ui, backend) = bridge::pair("default".into(), None);
    let mut chat = active();
    chat.segment = Some(0);
    chat.streamed = "held".into();
    assert!(delta(
        &json!({"segment":0,"offset":40,"text":"later"}),
        &mut chat,
        &backend
    ));
    assert_eq!(chat.streamed, "held");
}

#[test]
fn stream_offsets_count_utf16_units_and_never_split_a_pair() {
    assert_eq!(utf16_len("\u{1f680}"), 2);
    assert_eq!(utf16_len("\u{4f60}\u{597d}"), 2);
    assert_eq!(utf16_skip("a\u{1f680}b", 1), Some(1));
    assert_eq!(utf16_skip("a\u{1f680}b", 2), None);
    assert_eq!(utf16_skip("a\u{1f680}b", 3), Some(5));
}

#[test]
fn the_stored_answer_fills_in_whatever_was_not_streamed() {
    // A normal stream: only the unseen suffix is printed.
    assert_eq!(unstreamed_text("Hello Mercury", "Hello"), Some(" Mercury"));
    // Nothing left to print.
    assert_eq!(unstreamed_text("Hello", "Hello"), None);
    // The provider re-sent text, so the buffers differ mid-way: print from the
    // first difference instead of hiding the end of the reply.
    assert_eq!(
        unstreamed_text("Hello Mercury", "Hello there"),
        Some("Mercury")
    );
    assert_eq!(unstreamed_text("Hello", ""), Some("Hello"));
    assert_eq!(unstreamed_text("", ""), None);
}

#[test]
fn routed_stream_only_resumes_the_matching_active_reply() {
    let mut routed = active();
    let snapshot = json!({"running":true});
    let (mut ui, backend) = bridge::pair("default".into(), None);
    routed.streamed = "hello".into();
    assert!(!publish_routed_stream(
        &routed, "stale", &snapshot, &backend
    ));
    routed.running = false;
    assert!(!publish_routed_stream(
        &routed, "current", &snapshot, &backend
    ));
    assert!(ui.events.try_recv().is_err());
    routed.running = true;
    assert!(publish_routed_stream(
        &routed, "current", &snapshot, &backend
    ));
    assert_eq!(
        ui.events.try_recv().unwrap(),
        Event::Session(routed.id.clone())
    );
    assert_eq!(
        ui.events.try_recv().unwrap(),
        Event::Notice(format!("Plugin routed this turn to {}", routed.id))
    );
    assert_eq!(ui.events.try_recv().unwrap(), Event::Delta("hello".into()));
    assert_eq!(ui.events.try_recv().unwrap(), Event::Requests(vec![]));
    assert_eq!(ui.events.try_recv().unwrap(), Event::Busy(true));
    routed.streamed.clear();
    assert!(publish_routed_stream(
        &routed, "current", &snapshot, &backend
    ));
    assert_eq!(
        ui.events.try_recv().unwrap(),
        Event::Session(routed.id.clone())
    );
    assert_eq!(
        ui.events.try_recv().unwrap(),
        Event::Notice(format!("Plugin routed this turn to {}", routed.id))
    );
    assert_eq!(ui.events.try_recv().unwrap(), Event::Requests(vec![]));
    assert_eq!(ui.events.try_recv().unwrap(), Event::Busy(true));
    assert!(ui.events.try_recv().is_err());
}
