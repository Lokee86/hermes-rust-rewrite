use super::*;
use crate::interaction_tests::{element_texts, isolated_ui_test};
use serde_json::json;

fn conversation(count: usize) -> History {
    let mut history = History::default();
    history.turns = (0..count)
        .map(|index| mercury_engine::Turn {
            prompt: format!("Question {index}"),
            entries: vec![Entry::Assistant {
                text: format!(
                    "**Answer {index}**\n\n{}",
                    "A paragraph with a `code` sample.\n\n".repeat(4)
                ),
                calls: vec![],
                continuation: None,
            }],
            attachments: vec![],
            message_times: vec![],
            context: String::new(),
            model: "fixture".into(),
            status: Status::Complete,
        })
        .collect();
    history
}

#[test]
fn text_and_attachment_only_prompts_both_remain_visible() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.history = conversation(2);
        let turn = &mut app.history.turns[1];
        turn.prompt.clear();
        turn.attachments.push(serde_json::from_value(json!({
            "name": "notes.txt", "digest": "0".repeat(64), "media_type": "text/plain", "bytes": 4
        })).unwrap());
        let visible = element_texts(app.transcript(false));
        assert!(visible.iter().any(|text| text == "Question 0"));
        assert!(visible.iter().any(|text| text == "notes.txt"));
    });
}

#[test]
fn failed_turn_shows_the_reason_and_how_to_retry() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.history = conversation(1);
        let hint = tr("Send a follow-up to try again.");
        assert!(!element_texts(app.transcript(false)).iter().any(|text| text == hint));
        app.history.turns[0].status = Status::Failed("Provider unavailable".into());
        let visible = element_texts(app.transcript(false));
        assert!(visible.iter().any(|text| text == "Provider unavailable"));
        assert!(visible.iter().any(|text| text == hint));
    });
}

#[test]
fn opening_a_long_chat_only_lays_out_recent_turns() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let history = conversation(500);
        let wire = json!({"native_history": history});
        let started = std::time::Instant::now();
        let _ = app.gateway_update(remote::Update::snapshot(wire));
        let accepted = started.elapsed();
        let visible = element_texts(app.transcript(false));
        let questions = visible
            .iter()
            .filter(|label| label.starts_with("Question "))
            .count();
        eprintln!(
            "Decode and apply {accepted:?}, with first layout {:?}, {questions} mounted",
            started.elapsed()
        );
        assert_eq!(app.history, history);
        assert!(visible.iter().any(|text| text == "Question 499"));
        assert_eq!(questions, 8);
        assert_eq!(app.rendered.len(), 8);
        assert!(!visible.iter().any(|text| text == "Question 491"));
        assert!(visible.iter().any(|text| text == "Show earlier messages"));
    });
}

fn first_span(app: &Mercury, row: usize, entry: usize) -> String {
    let content = app.rendered[row][entry].as_ref().unwrap();
    let markdown::Item::Paragraph(text) = &content.items()[0] else {
        panic!("missing reply")
    };
    text.spans(Theme::Light.into())[0].text.to_string()
}

#[test]
fn paging_preserves_absolute_turns_and_discarded_pages_can_be_revisited() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let original = conversation(25);
        app.accept_snapshot(original.clone());
        let epoch = app.run_id;
        let messages =
            crate::interaction_tests::click_label(app.transcript(true), "Show earlier messages");
        assert_eq!(messages.len(), 1);
        let _ = app.update(messages.into_iter().next().unwrap());
        assert_eq!(app.visible_turns(), 9..25);
        assert_eq!(app.chat_anchor.unwrap().turn, 16);
        assert!(!app.follow_stream);
        assert_eq!(first_span(&app, 0, 0), "Answer 9");
        assert_eq!(first_span(&app, 15, 0), "Answer 24");

        let _ = app.update(Message::HistoryPage(epoch, Direction::Earlier));
        assert_eq!(app.visible_turns(), 1..17);
        assert_eq!(first_span(&app, 15, 0), "Answer 16");
        let _ = app.update(Message::HistoryPage(epoch, Direction::Earlier));
        assert_eq!(app.visible_turns(), 0..9);
        assert_eq!(app.chat_anchor.unwrap().turn, 0);
        let _ = app.update(Message::HistoryPage(epoch, Direction::Earlier));
        assert_eq!(app.visible_turns(), 0..9);

        let _ = app.update(Message::HistoryPage(epoch, Direction::Newer));
        assert_eq!(app.visible_turns(), 1..17);
        assert_eq!(app.chat_anchor.unwrap().turn, 9);
        let _ = app.update(Message::HistoryPage(epoch, Direction::Newer));
        assert_eq!(app.visible_turns(), 9..25);
        assert_eq!(app.chat_anchor.unwrap().turn, 17);
        let _ = app.update(Message::HistoryPage(epoch, Direction::Newer));
        assert_eq!(app.visible_turns(), 9..25);
        assert_eq!(app.history, original);

        let _ = app.update(Message::HistoryPage(epoch, Direction::Latest));
        assert!(app.follow_stream && app.chat_anchor.is_none());
        assert_eq!(app.visible_turns(), 17..25);
        let _ = app.update(Message::HistoryPage(
            epoch.wrapping_add(1),
            Direction::Earlier,
        ));
        assert_eq!(
            app.visible_turns(),
            17..25,
            "stale click from a different chat"
        );
    });
}

#[test]
fn streaming_while_reading_older_turns_never_writes_into_the_last_visible_reply() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let mut history = conversation(32);
        history.turns[31].status = Status::Running;
        app.accept_snapshot(history);
        for _ in 0..2 {
            let _ = app.show_page(app.run_id, Direction::Earlier);
        }
        assert_eq!(app.visible_turns(), 8..24);
        let _ = app.update(Message::FinishChatScrollRestore(app.scroll_restore_epoch));
        let _ = app.scrolled(false, true, Default::default());
        assert!(
            !app.follow_stream,
            "the bottom of a historical page is not live"
        );
        let mut refreshed = app.history.clone();
        refreshed.turns[8].entries = vec![Entry::Assistant {
            text: "Edited".into(),
            calls: vec![],
            continuation: None,
        }];
        app.accept_snapshot(refreshed);
        assert_eq!(app.visible_turns(), 8..24);
        assert_eq!(first_span(&app, 0, 0), "Edited");
        for (kind, text) in [
            ("message.correction", "redirect"),
            ("reasoning.delta", "step"),
            ("message.delta", "reply"),
        ] {
            let _ = app.gateway_update(remote::Update::Event(
                json!({"type":kind,"payload":{"text":text}}),
            ));
        }
        assert_eq!(app.rendered[15].len(), 1);
        assert_eq!(first_span(&app, 15, 0), "Answer 23");
        assert_eq!(app.chat.thinking[&(31, 2)], "step");
        let _ = app.follow_submission();
        assert!(app.follow_stream);
        assert_eq!(app.visible_turns(), 24..32);
        assert_eq!(first_span(&app, 7, 2), "reply");
        let _ = app.gateway_update(remote::Update::Deltas(vec![
            json!({"payload":{"text":"!"}}),
        ]));
        assert_eq!(first_span(&app, 7, 2), "reply!");
        app.accept_snapshot(app.history.clone());
        assert_eq!(first_span(&app, 7, 2), "reply!");

        let _ = app.show_page(app.run_id, Direction::Earlier);
        app.accept_snapshot(conversation(2));
        assert_eq!(app.visible_turns(), 0..2);
        assert_eq!(first_span(&app, 1, 0), "Answer 1");
        assert!(app.follow_stream && app.chat_anchor.is_none());
        app.accept_snapshot(History::default());
        assert!(app.rendered.is_empty() && app.visible_turns().is_empty());
    });
}

#[test]
fn oversized_turns_remain_whole_and_each_page_makes_progress() {
    let mut history = conversation(4);
    history.turns[1].entries = vec![Entry::User { text: "a".into() }; 65];
    history.turns[2].entries = vec![Entry::Tool {
        id: "t".into(),
        name: "read".into(),
        approved: true,
        result: "界".repeat(9_000),
        content: None,
    }];
    let mut page = chat_scroll::latest(&history.turns);
    assert_eq!(page, 3..4);
    for expected in [2..4, 1..3, 0..2] {
        let (next, turn) = chat_scroll::adjacent(&history.turns, page, Direction::Earlier).unwrap();
        assert_eq!(next, expected);
        assert_eq!(turn, expected.start);
        page = next;
    }
    assert!(chat_scroll::adjacent(&history.turns, page, Direction::Earlier).is_none());
}

#[test]
fn page_budgets_include_the_exact_byte_and_entry_limits() {
    let mut history = conversation(2);
    let turns = &mut history.turns;
    for turn in turns.iter_mut() {
        turn.prompt.clear();
        turn.entries.clear();
    }
    turns[0].prompt = "界".repeat(8192);
    assert_eq!(chat_scroll::latest(turns), 0..2);
    turns[1].prompt.push('x');
    assert_eq!(chat_scroll::latest(turns), 1..2);
    turns[0].prompt.clear();
    let entry = Entry::User { text: "x".into() };
    turns[0].entries = vec![entry.clone(); 63];
    turns[1].entries.push(entry.clone());
    assert_eq!(chat_scroll::latest(turns), 0..2);
    turns[1].entries.push(entry);
    assert_eq!(chat_scroll::latest(turns), 1..2);
}

#[test]
fn page_controls_reflect_both_ends_and_render_the_correct_reply() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        let mut history = conversation(25);
        history.turns[18].entries = vec![Entry::Assistant {
            text: String::new(),
            calls: vec![],
            continuation: None,
        }];
        app.accept_snapshot(history);
        let latest = element_texts(app.transcript(false));
        assert!(latest.iter().any(|s| s == "Show earlier messages"));
        assert!(
            !latest
                .iter()
                .any(|s| s == "Show newer messages" || s == "Jump to latest")
        );
        assert_eq!(
            latest.iter().filter(|s| *s == "No text response.").count(),
            1
        );

        // Keep both replies nonempty so the same action buttons are present.
        // Only the rendered Markdown should change the distance between prompts.
        let gap = |app: &Mercury| {
            let rows = crate::interaction_tests::element_text_layout(app.transcript(false));
            let y = |name: &str| rows.iter().find(|(s, _)| s == name).unwrap().1.y;
            y("Question 18") - y("Question 17")
        };
        let with_reply = gap(&app);
        let mut shorter = app.history.clone();
        shorter.turns[18].status = Status::Running;
        app.accept_snapshot(shorter.clone());
        let live = element_texts(app.transcript(false));
        assert!(live.iter().any(|s| s == "Thinking…"));
        assert!(!live.iter().any(|s| s == "No text response."));
        shorter.turns[17].entries = vec![Entry::Assistant {
            text: "17. Short reply".into(),
            calls: vec![],
            continuation: None,
        }];
        app.accept_snapshot(shorter);
        // The list marker is a text widget produced by the Markdown renderer.
        let labels = element_texts(app.transcript(false));
        assert!(labels.iter().any(|s| s == "17."));
        assert!(gap(&app) < with_reply);

        for _ in 0..2 {
            let _ = app.show_page(app.run_id, Direction::Earlier);
        }
        let middle = element_texts(app.transcript(false));
        for label in [
            "Show earlier messages",
            "Show newer messages",
            "Jump to latest",
        ] {
            assert!(middle.iter().any(|s| s == label), "{label}");
        }
        let _ = app.show_page(app.run_id, Direction::Earlier);
        let first = element_texts(app.transcript(true));
        assert!(!first.iter().any(|s| s == "Show earlier messages"));
        assert!(first.iter().any(|s| s == "Show newer messages"));
        assert!(first.iter().any(|s| s == "Jump to latest"));
    });
}

#[test]
fn reading_at_the_tail_survives_refresh_and_ignores_inactive_scroll_events() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.accept_snapshot(conversation(17));
        let _ = app.show_page(app.run_id, Direction::Earlier);
        assert_eq!(app.visible_turns(), 1..17);
        let anchor = app.chat_anchor.unwrap().turn;
        app.accept_snapshot(app.history.clone());
        assert_eq!(app.visible_turns(), 1..17);
        assert_eq!(app.chat_anchor.unwrap().turn, anchor);
        assert!(!app.follow_stream);
        let hud = app.hud_transcript_active();
        app.chat_scroll = Some(widget::scrollable::AbsoluteOffset { x: 0.0, y: 32.0 });
        app.pending_scroll_restore = true;
        let _ = app.scrolled(hud, true, Default::default());
        assert!(!app.follow_stream);
        assert_eq!(app.chat_scroll.unwrap().y, 32.0);
        app.pending_scroll_restore = false;
        let _ = app.scrolled(!hud, true, Default::default());
        assert!(!app.follow_stream);
        assert_eq!(app.chat_scroll.unwrap().y, 32.0);
        let _ = app.scrolled(hud, true, Default::default());
        assert!(app.follow_stream && app.chat_anchor.is_none());
    });
}

#[test]
fn live_jump_arrow_is_only_shown_while_reading_away_from_a_running_reply() {
    isolated_ui_test(|| {
        let (mut app, _) = Mercury::new();
        app.accept_snapshot(conversation(2));
        for (running, following, expected) in [
            (false, false, false),
            (true, true, false),
            (true, false, true),
            (false, true, false),
        ] {
            app.running = running;
            app.follow_stream = following;
            let labels = element_texts(app.chat());
            assert_eq!(labels.iter().any(|s| s == "\u{ea9a}"), expected);
        }
    });
}
