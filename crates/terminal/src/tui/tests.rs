use crossterm::event::{Event as Input, KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};
use tokio::sync::mpsc;

use super::{
    editor::{Editor, clean},
    handle_event,
    model::App,
    view,
};
use crate::bridge::{Command, Event, PendingRequest, RequestKind, Response};

fn key(code: KeyCode, modifiers: KeyModifiers) -> Input {
    Input::Key(KeyEvent::new(code, modifiers))
}

fn screen(app: &mut App, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| view::draw(frame, app)).unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect()
}

#[test]
fn editor_deletes_whole_emoji_and_combining_graphemes() {
    let mut editor = Editor::default();
    editor.insert("a👩‍🚀e\u{301}");
    editor.key(KeyCode::Backspace);
    assert_eq!(editor.text, "a👩‍🚀");
    editor.key(KeyCode::Left);
    assert_eq!(editor.cursor, 1);
    editor.key(KeyCode::Delete);
    assert_eq!(editor.text, "a");
    editor.key(KeyCode::Home);
    editor.key(KeyCode::Backspace);
    assert_eq!(editor.cursor, 0);
}

#[test]
fn multiline_navigation_and_line_edits_preserve_other_lines() {
    let mut editor = Editor::default();
    editor.insert("first\n世界abc\nlast");
    editor.key(KeyCode::Up);
    assert_eq!(&editor.text[..editor.cursor], "first\n世界ab");
    editor.key(KeyCode::Home);
    editor.key(KeyCode::Down);
    assert_eq!(&editor.text[..editor.cursor], "first\n世界abc\n");
    editor.key(KeyCode::End);
    editor.clear_line();
    assert_eq!(editor.text, "first\n世界abc\n");
}

#[test]
fn paste_and_gateway_text_cannot_emit_control_characters() {
    let unsafe_text = "hello\u{1b}]52;c;secret\u{7}\r\n\tworld\u{202e}\u{85}";
    let safe = clean(unsafe_text);
    assert_eq!(safe, "hello]52;c;secret\n    world");
    assert!(!safe.chars().any(|c| c.is_control() && c != '\n'));
    let mut app = App::new(unsafe_text, None);
    app.receive(Event::History {
        user: false,
        text: unsafe_text.into(),
    });
    assert_eq!(app.messages[0].text, safe);
    assert!(!screen(&mut app, 80, 24).contains('\u{1b}'));
}

#[test]
fn paste_is_a_draft_and_never_submits_newlines() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    handle_event(Input::Paste("one\ntwo".into()), &mut app, &tx).unwrap();
    assert_eq!(app.editor.text, "one\ntwo");
    assert!(rx.try_recv().is_err());
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(matches!(rx.try_recv().unwrap(), Command::Send(text) if text == "one\ntwo"));
    assert!(app.busy);
    assert_eq!(app.messages.len(), 2);
}

#[test]
fn busy_enter_keeps_the_next_draft_and_escape_cancels() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.begin("first".into());
    app.editor.insert("next");
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(app.editor.text, "next");
    handle_event(key(KeyCode::Esc, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(matches!(rx.try_recv().unwrap(), Command::Cancel));
    assert_eq!(app.status, "Cancelling…");
}

#[test]
fn help_newline_and_quit_have_independent_shortcuts() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    handle_event(key(KeyCode::Enter, KeyModifiers::ALT), &mut app, &tx).unwrap();
    handle_event(
        key(KeyCode::Char('j'), KeyModifiers::CONTROL),
        &mut app,
        &tx,
    )
    .unwrap();
    assert_eq!(app.editor.text, "\n\n");
    handle_event(key(KeyCode::F(1), KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(app.help);
    assert!(
        handle_event(
            key(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &mut app,
            &tx
        )
        .unwrap()
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn new_chat_clears_transcript_and_preserves_unsent_draft() {
    let mut app = App::new("default", Some("session-123"));
    app.receive(Event::History {
        user: true,
        text: "old".into(),
    });
    app.editor.insert("draft");
    let (tx, mut rx) = mpsc::unbounded_channel();
    handle_event(
        key(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &mut app,
        &tx,
    )
    .unwrap();
    assert!(matches!(rx.try_recv().unwrap(), Command::New));
    assert!(app.messages.is_empty());
    assert!(app.session.is_none());
    assert_eq!(app.editor.text, "draft");
}

#[test]
fn response_streams_into_one_message_and_error_allows_retry() {
    let mut app = App::new("default", None);
    app.begin("question".into());
    app.receive(Event::Delta("hel".into()));
    app.receive(Event::Delta("lo".into()));
    assert_eq!(app.messages[1].text, "hello");
    assert_eq!(app.messages.len(), 2);
    app.receive(Event::Error("Provider unavailable".into()));
    assert!(!app.busy);
    assert!(app.messages.last().unwrap().failed);
    assert!(screen(&mut app, 80, 24).contains("Provider unavailable"));
    app.begin("retry".into());
    app.receive(Event::Delta("yes".into()));
    app.receive(Event::Done);
    assert!(!app.busy);
    assert_eq!(app.messages.last().unwrap().text, "yes");
}

#[test]
fn scrolling_stays_put_during_streaming_until_follow_resumes() {
    let mut app = App::new("default", None);
    app.begin("question".into());
    app.receive(Event::Delta("line\n".repeat(40)));
    screen(&mut app, 60, 18);
    let bottom = app.max_scroll;
    app.scroll_up(5);
    assert_eq!(app.scroll, bottom - 5);
    app.receive(Event::Delta("more\n".repeat(5)));
    screen(&mut app, 60, 18);
    assert_eq!(app.scroll, bottom - 5);
    app.scroll_down(usize::MAX);
    assert!(app.follow);
    assert_eq!(app.scroll, app.max_scroll);
}

#[test]
fn welcome_help_and_transcript_fit_small_and_large_terminals() {
    for (width, height) in [
        (1, 1),
        (11, 5),
        (12, 6),
        (20, 8),
        (40, 12),
        (80, 24),
        (160, 50),
    ] {
        let mut app = App::new("default", None);
        let welcome = screen(&mut app, width, height);
        assert!(!welcome.is_empty());
        app.help = true;
        screen(&mut app, width, height);
        app.help = false;
        app.begin("one\ntwo 世界".into());
        app.receive(Event::Delta("A response 👩‍🚀. ".repeat(25)));
        app.editor.insert("A long draft. ".repeat(80).as_str());
        screen(&mut app, width, height);
    }
}

#[test]
fn welcome_uses_mercury_brand_and_keyboard_discovery() {
    let mut app = App::new("work", None);
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("Mercury v"));
    assert!(text.contains("Reliquary"));
    assert!(text.contains("F1 for help"));
    assert!(text.contains("Alt+Enter newline"));
}

#[test]
fn composer_wrap_accounts_for_wide_and_combining_glyphs() {
    let text = "a世界e\u{301}";
    let (lines, cursor) = view::wrap(text, 4, Some(text.len()));
    assert_eq!(lines, vec!["a世", "界e\u{301}"]);
    assert_eq!(cursor, (1, 3));
    let (lines, cursor) = view::wrap("abcd", 4, Some(4));
    assert_eq!(lines, vec!["abcd", ""]);
    assert_eq!(cursor, (1, 0));
}

#[test]
fn draft_limit_keeps_utf8_boundaries_and_word_delete_is_safe() {
    let mut editor = Editor::default();
    editor.insert(&"世".repeat(60_000));
    assert!(editor.text.len() <= 128 * 1024);
    assert_eq!(editor.cursor, editor.text.len());
    editor.clear();
    editor.insert("hello 世界  ");
    editor.delete_word();
    assert_eq!(editor.text, "hello ");
    editor.delete_word();
    assert_eq!(editor.text, "");
}

#[test]
fn disconnected_submission_preserves_draft_for_recovery() {
    let mut app = App::new("default", None);
    app.editor.insert("keep this");
    let (tx, rx) = mpsc::unbounded_channel();
    drop(rx);
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(!app.connected);
    assert_eq!(app.editor.text, "keep this");
    assert!(app.messages.iter().all(|message| !message.user));
    assert!(
        app.messages
            .last()
            .unwrap()
            .text
            .contains("gateway connection closed")
    );
}

#[test]
fn resumed_busy_state_blocks_send_and_allows_cancellation_without_deltas() {
    let mut app = App::new("default", Some("resumed"));
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.receive(Event::History {
        user: true,
        text: "Existing request".into(),
    });
    app.receive(Event::Busy(true));
    app.receive(Event::Status("Following the active turn".into()));
    app.editor.insert("next request");
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(app.messages.len(), 1);
    assert_eq!(app.editor.text, "next request");
    assert!(
        !handle_event(
            key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut app,
            &tx
        )
        .unwrap()
    );
    assert_eq!(rx.try_recv().unwrap(), Command::Cancel);
    app.receive(Event::Busy(false));
    assert!(!app.busy);
}

#[test]
fn pending_approval_notice_can_keep_the_turn_cancellable() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.begin("request".into());
    app.receive(Event::Error(
        "Approval needed; inspect with mercury-cli pending".into(),
    ));
    app.receive(Event::Busy(true));
    app.receive(Event::Status(
        "Approval pending; Esc cancels the active turn".into(),
    ));
    assert!(app.busy);
    assert!(screen(&mut app, 100, 30).contains("Approval needed"));
    handle_event(key(KeyCode::Esc, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert_eq!(rx.try_recv().unwrap(), Command::Cancel);
    app.receive(Event::Done);
    app.receive(Event::Status("Turn cancelled".into()));
    assert!(!app.busy);
    assert_eq!(app.status, "Turn cancelled");
}

#[test]
fn correction_creates_a_user_entry_between_assistant_segments() {
    let mut app = App::new("default", None);
    app.begin("original".into());
    app.receive(Event::Delta("first segment".into()));
    app.receive(Event::History {
        user: true,
        text: "redirect".into(),
    });
    app.receive(Event::Busy(true));
    app.receive(Event::Delta("second segment".into()));
    let entries: Vec<_> = app
        .messages
        .iter()
        .map(|message| (message.user, message.text.as_str()))
        .collect();
    assert_eq!(
        entries,
        [
            (true, "original"),
            (false, "first segment"),
            (true, "redirect"),
            (false, "second segment")
        ]
    );
}

#[test]
fn correction_before_first_delta_removes_empty_assistant_placeholder() {
    let mut app = App::new("default", None);
    app.begin("original".into());
    app.receive(Event::History {
        user: true,
        text: "redirect".into(),
    });
    app.receive(Event::Delta("answer".into()));
    assert_eq!(app.messages.len(), 3);
    assert!(app.messages[1].user);
    assert_eq!(app.messages[2].text, "answer");
}

#[test]
fn idle_ctrl_c_quits_and_ctrl_q_quits_while_busy() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    assert!(
        handle_event(
            key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &mut app,
            &tx
        )
        .unwrap()
    );
    app.begin("request".into());
    assert!(
        handle_event(
            key(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &mut app,
            &tx
        )
        .unwrap()
    );
    assert!(rx.try_recv().is_err());
}

#[test]
fn help_consumes_keys_without_mutating_underlying_draft_or_chat() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.editor.insert("draft");
    app.help = true;
    handle_event(
        key(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &mut app,
        &tx,
    )
    .unwrap();
    assert!(!app.help);
    assert_eq!(app.editor.text, "draft");
    assert!(rx.try_recv().is_err());
    app.help = true;
    handle_event(Input::Paste("unexpected".into()), &mut app, &tx).unwrap();
    assert_eq!(app.editor.text, "draft");
}

#[test]
fn whitespace_only_messages_and_new_chat_while_busy_send_nothing() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.editor.insert(" \n ");
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(app.messages.is_empty());
    app.begin("request".into());
    handle_event(
        key(KeyCode::Char('n'), KeyModifiers::CONTROL),
        &mut app,
        &tx,
    )
    .unwrap();
    assert_eq!(app.messages.len(), 2);
    assert!(rx.try_recv().is_err());
}

fn approval(id: &str, generation: u64) -> PendingRequest {
    PendingRequest {
        id: id.into(),
        generation,
        title: "Run shell command".into(),
        details: "Tool: shell\nCommand: cargo test\nScope: current workspace".into(),
        kind: RequestKind::Approval {
            allow_once: true,
            allow_deny: true,
        },
    }
}

#[test]
fn approval_never_submits_automatically_and_defaults_to_deny() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.receive(Event::Requests(vec![approval("prompt-1", 7)]));
    assert!(app.requests.open);
    assert!(!app.requests.approve);
    let text = screen(&mut app, 100, 30);
    assert!(text.contains("Run shell command"));
    assert!(text.contains("cargo test"));
    assert!(rx.try_recv().is_err());
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert_eq!(
        rx.try_recv().unwrap(),
        Command::Respond {
            id: "prompt-1".into(),
            generation: 7,
            response: Response::Deny
        }
    );
    assert!(app.requests.waiting);
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(rx.try_recv().is_err());
}

#[test]
fn approving_once_requires_selecting_it_and_explicit_enter() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.receive(Event::Requests(vec![approval("prompt-2", 8)]));
    handle_event(key(KeyCode::Right, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(rx.try_recv().is_err());
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert_eq!(
        rx.try_recv().unwrap(),
        Command::Respond {
            id: "prompt-2".into(),
            generation: 8,
            response: Response::ApproveOnce
        }
    );
}

#[test]
fn dismissed_requests_stay_dismissed_on_refresh_and_reopen_with_f2() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.receive(Event::Requests(vec![approval("prompt-1", 7)]));
    handle_event(key(KeyCode::Esc, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(!app.requests.open);
    app.receive(Event::Requests(vec![approval("prompt-1", 7)]));
    assert!(!app.requests.open);
    assert!(screen(&mut app, 100, 30).contains("F2 to review"));
    handle_event(key(KeyCode::F(2), KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(app.requests.open);
    assert!(rx.try_recv().is_err());
    app.receive(Event::Requests(vec![approval("prompt-1", 8)]));
    assert!(!app.requests.approve);
    assert_eq!(app.requests.current().unwrap().generation, 8);
}

#[test]
fn clarification_uses_its_own_multiline_draft_and_explicit_submission() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.editor.insert("main draft");
    app.receive(Event::Requests(vec![PendingRequest {
        id: "question-1".into(),
        generation: 3,
        title: "Which environment?".into(),
        details: "Choose the environment to inspect.".into(),
        kind: RequestKind::Clarification,
    }]));
    handle_event(
        key(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &mut app,
        &tx,
    )
    .unwrap();
    assert!(rx.try_recv().is_err());
    handle_event(Input::Paste("staging".into()), &mut app, &tx).unwrap();
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    handle_event(Input::Paste("read only".into()), &mut app, &tx).unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(app.editor.text, "main draft");
    handle_event(
        key(KeyCode::Char('s'), KeyModifiers::CONTROL),
        &mut app,
        &tx,
    )
    .unwrap();
    assert_eq!(
        rx.try_recv().unwrap(),
        Command::Respond {
            id: "question-1".into(),
            generation: 3,
            response: Response::Answer("staging\nread only".into())
        }
    );
}

#[test]
fn request_errors_are_visible_and_unoffered_choices_cannot_be_sent() {
    let mut app = App::new("default", None);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mut request = approval("limited", 1);
    request.kind = RequestKind::Approval {
        allow_once: false,
        allow_deny: true,
    };
    app.receive(Event::Requests(vec![request.clone()]));
    handle_event(key(KeyCode::Right, KeyModifiers::NONE), &mut app, &tx).unwrap();
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(rx.try_recv().is_err());
    handle_event(key(KeyCode::Left, KeyModifiers::NONE), &mut app, &tx).unwrap();
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert!(matches!(
        rx.try_recv().unwrap(),
        Command::Respond {
            response: Response::Deny,
            ..
        }
    ));
    app.receive(Event::Error(
        "The request expired; review refreshed details".into(),
    ));
    app.receive(Event::Requests(vec![request]));
    assert!(!app.requests.waiting);
    assert!(screen(&mut app, 100, 30).contains("The request expired"));
}

#[test]
fn request_modals_render_on_small_screens_and_pending_updates_close_them() {
    for (width, height) in [(12, 6), (20, 8), (40, 12), (80, 24)] {
        let mut app = App::new("default", None);
        app.receive(Event::Requests(vec![
            approval("one", 1),
            approval("two", 1),
        ]));
        screen(&mut app, width, height);
        app.requests.next();
        assert_eq!(app.requests.current().unwrap().id, "two");
        assert!(!app.requests.approve);
        app.receive(Event::Requests(Vec::new()));
        assert!(!app.requests.open);
    }
}

#[test]
fn command_results_start_at_their_first_lines_and_allow_paging() {
    let mut app = App::new("default", None);
    app.begin("/commands".into());
    app.receive(Event::Delta(format!(
        "/model - choose model\n{}",
        "other command\n".repeat(80)
    )));
    app.receive(Event::Done);
    let top = screen(&mut app, 80, 24);
    assert!(top.contains("/model - choose model"));
    assert!(!app.follow);
    let first = app.scroll;
    app.scroll_down(10);
    screen(&mut app, 80, 24);
    assert!(app.scroll > first);
}

#[test]
fn fully_typed_model_command_is_forwarded_even_with_completion_visible() {
    let mut app = App::new("default", None);
    app.receive(Event::Commands(vec![
        crate::bridge::SlashCommand {
            name: "/model".into(),
            description: "Choose".into(),
        },
        crate::bridge::SlashCommand {
            name: "/models".into(),
            description: "List".into(),
        },
    ]));
    let (tx, mut rx) = mpsc::unbounded_channel();
    app.editor.insert("/model");
    handle_event(key(KeyCode::Down, KeyModifiers::NONE), &mut app, &tx).unwrap();
    handle_event(key(KeyCode::Enter, KeyModifiers::NONE), &mut app, &tx).unwrap();
    assert_eq!(rx.try_recv().unwrap(), Command::Slash("/model".into()));
}

#[test]
fn welcome_sections_toggle_and_reflow_without_losing_draft() {
    let mut app = App::new("default", None);
    let (sender, mut rx) = mpsc::unbounded_channel();
    let start = screen(&mut app, 106, 29);
    assert!(start.contains("▾ Available Tools") && start.contains("▸ Available Skills"));
    app.editor.insert("unfinished");
    handle_event(key(KeyCode::F(5), KeyModifiers::NONE), &mut app, &sender).unwrap();
    let small = screen(&mut app, 74, 23);
    assert!(small.contains("▾ Available Skills") && small.contains("unfinished"));
    assert!(!small.contains("⣿"));
    let row = app.sections.tools_row.unwrap();
    app.sections.toggle_at(row);
    assert!(screen(&mut app, 106, 29).contains("▸ Available Tools"));
    assert!(rx.try_recv().is_err());
}

#[test]
fn help_stays_reachable_in_a_short_terminal() {
    let mut app = App::new("default", None);
    let (sender, _) = mpsc::unbounded_channel();
    app.help = true;
    let screen_start = screen(&mut app, 36, 11);
    assert!(screen_start.contains("Enter") && screen_start.contains("scroll"));
    handle_event(key(KeyCode::End, KeyModifiers::NONE), &mut app, &sender).unwrap();
    assert!(screen(&mut app, 36, 11).contains("Esc to close"));
    handle_event(key(KeyCode::Esc, KeyModifiers::NONE), &mut app, &sender).unwrap();
    assert!(!app.help && app.help_scroll == 0);
}

#[test]
fn narrow_picker_wraps_the_current_description_without_losing_commands() {
    let mut app = App::new("default", None);
    app.receive(Event::Commands(vec![crate::bridge::SlashCommand {
        name: "/demo".into(),
        description: "Read the active conversation and display all available messages".into(),
    }]));
    app.editor.insert("/demo");
    let text = screen(&mut app, 44, 17);
    assert!(
        text.contains("/demo")
            && text.contains("Read the active conversation")
            && text.contains("all available messages"),
        "{text}"
    );
    assert!(!text.contains("conver…"));
}
