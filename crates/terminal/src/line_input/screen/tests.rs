use super::*;
use crate::{bridge, line_input::display_width};
use crossterm::event::MouseEvent;

fn screen() -> Screen {
    let mut info = Info::default();
    info.model = "provider/fixture-model".into();
    let mut screen = Screen::new(info, "default", None);
    screen.catalog(bridge::catalog(&serde_json::Value::Null));
    screen
}

fn press(screen: &mut Screen, editor: &mut Editor, code: KeyCode) -> Action {
    screen.key(editor, KeyEvent::new(code, KeyModifiers::NONE))
}

#[test]
fn every_terminal_entry_is_selectable_without_implicit_submission() {
    let mut screen = screen();
    let mut editor = Editor::default();
    for row in bridge::local_commands() {
        editor.replace(row.name.clone());
        assert!(matches!(
            press(&mut screen, &mut editor, KeyCode::Tab),
            Action::Edit
        ));
        assert_eq!(editor.text, format!("{} ", row.name));
        assert!(matches!(
            press(&mut screen, &mut editor, KeyCode::Enter),
            Action::Submit
        ));
        assert_eq!(screen.submit(&mut editor, false).trim(), row.name);
    }
}

#[test]
fn shortcuts_picker_and_paste_preserve_user_input() {
    let mut screen = screen();
    let mut editor = Editor::default();
    press(&mut screen, &mut editor, KeyCode::F(1));
    for code in [KeyCode::Down, KeyCode::Up, KeyCode::BackTab, KeyCode::Enter] {
        assert!(matches!(
            press(&mut screen, &mut editor, code),
            Action::Edit
        ));
    }
    assert_eq!(editor.text, "/worktree ");
    editor.replace("/plu".into());
    press(&mut screen, &mut editor, KeyCode::Esc);
    assert!(
        screen
            .overlay(&editor, 60, 12, &Theme { skin: "mint" })
            .is_empty()
    );
    press(&mut screen, &mut editor, KeyCode::Esc);
    assert!(editor.text.is_empty());
    press(&mut screen, &mut editor, KeyCode::Char('?'));
    assert_eq!(
        screen
            .overlay(&editor, 60, 12, &Theme { skin: "blue" })
            .len(),
        5
    );
    press(&mut screen, &mut editor, KeyCode::Esc);
    screen.input(&mut editor, Event::Paste("你好\r\n/quit\x1b".into()));
    screen.key(
        &mut editor,
        KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT),
    );
    screen.append("A streamed response");
    screen.catalog(vec![]);
    assert_eq!(screen.submit(&mut editor, true), "你好\n/quit\n");
    screen.busy(true);
    assert!(matches!(
        press(&mut screen, &mut editor, KeyCode::Esc),
        Action::Interrupt
    ));
}

#[test]
fn frame_diff_resize_and_mouse_scroll_keep_the_cursor_in_bounds() {
    let mut screen = screen();
    let mut editor = Editor::default();
    let mut prefs = Preferences::default();
    let mut vt = vt100::Parser::new(30, 100, 0);
    let mut bytes = vec![];
    screen
        .draw(&mut bytes, &editor, &prefs, "Ready", 100, 30)
        .unwrap();
    vt.process(&bytes);
    let text = vt.screen().contents();
    for expected in [
        "Mercury",
        "Available Tools",
        "Available Skills",
        "fixture-model",
        "❯",
    ] {
        assert!(text.contains(expected), "{text}");
    }
    bytes.clear();
    screen
        .draw(&mut bytes, &editor, &prefs, "Ready", 100, 30)
        .unwrap();
    assert!(bytes.len() < 24);
    for code in 2..=4 {
        press(&mut screen, &mut editor, KeyCode::F(code));
    }
    assert_eq!(screen.welcome.expanded, [false, true, true]);
    screen.reset();
    screen.append(&"Mercury: hello\n".repeat(60));
    screen.append("### Code\n```rust\nlet n = 10;\n```\n");
    screen.input(
        &mut editor,
        Event::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 1,
            row: 10,
            modifiers: KeyModifiers::NONE,
        }),
    );
    assert_eq!(screen.history.scroll, 3);
    editor.insert("界🌍\nnew line");
    for (w, h, bar) in [
        (1, 1, "off"),
        (3, 3, "top"),
        (17, 9, "off"),
        (84, 20, "bottom"),
    ] {
        prefs.statusbar = bar.into();
        screen.input(&mut editor, Event::Resize(w, h));
        bytes.clear();
        screen
            .draw(&mut bytes, &editor, &prefs, "Ready", w, h)
            .unwrap();
        assert_eq!(screen.previous.len(), usize::from(h));
        for row in &screen.previous {
            assert!(display_width(row) <= usize::from(w), "{row}");
        }
    }
    screen.key(
        &mut editor,
        KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL),
    );
    assert_eq!(screen.history.scroll, 0);
}

#[test]
fn a_completed_turn_requires_text_on_the_assistant_row() {
    for (chunks, expected_difference) in [
        (&["Hello ", "terminal"][..], None),
        (&[][..], Some((3, "☿ Hello terminal", "☿".to_owned()))),
    ] {
        let mut screen = screen();
        screen.reset();
        let mut editor = Editor::default();
        let prefs = Preferences::default();
        let (width, height) = (94, 28);
        let mut terminal = vt100::Parser::new(height, width, 0);
        let mut bytes = Vec::new();

        // Use the reply text as the prompt so a user echo cannot pass the check.
        screen.input(&mut editor, Event::Paste("Hello terminal".into()));
        assert!(matches!(
            press(&mut screen, &mut editor, KeyCode::Enter),
            Action::Submit
        ));
        assert_eq!(screen.submit(&mut editor, false), "Hello terminal");
        screen.append("☿ Mercury › ");
        screen.busy(true);
        screen
            .draw(&mut bytes, &editor, &prefs, "Sending", width, height)
            .unwrap();
        terminal.process(&bytes);

        for chunk in chunks {
            screen.append(chunk);
        }
        screen.busy(false);
        screen.append("\n");
        bytes.clear();
        screen
            .draw(&mut bytes, &editor, &prefs, "Ready", width, height)
            .unwrap();
        terminal.process(&bytes);

        let frame = terminal.screen();
        assert!(frame.rows(0, width).last().unwrap().contains("Ready"));
        let difference = frame
            .rows(0, width)
            .enumerate()
            .skip(1)
            .zip(["❯ Hello terminal", "☿ Hello terminal"])
            .find_map(|((index, row), expected)| {
                let actual = row.trim_end();
                (actual != expected).then(|| (index + 1, expected, actual.to_owned()))
            });
        assert_eq!(
            difference, expected_difference,
            "first differing screen row"
        );
    }
}

#[test]
fn appending_a_stream_keeps_the_scrolled_view_anchored() {
    let mut history = transcript::Transcript::default();
    let theme = Theme { skin: "light" };
    history.append("a\nb\nc\nd\ne\n");
    history.scroll_by(1);
    let first = history.window(&[], 28, 3, &theme);
    history.append("f\ng");
    let second = history.window(&[], 28, 3, &theme);
    for (old, new) in first.iter().zip(second) {
        assert_eq!(
            old.split_once("   ").unwrap().0,
            new.split_once("   ").unwrap().0
        );
    }
    history.scroll_by(-100);
    assert!(
        history
            .window(&[], 28, 3, &theme)
            .last()
            .unwrap()
            .contains('g')
    );
}

#[test]
fn composer_reserves_the_profile_prompt_and_scrolls_with_the_cursor() {
    let mut editor = Editor::default();
    let t = Theme { skin: "default" };
    for (width, profile, prompt) in [
        (89, "team", "❯ "),
        (90, "default", "❯ "),
        (90, "team", "team ❯ "),
    ] {
        let content = composer::render(&editor, width, 9, &t, false, profile);
        assert_eq!(content.x, prompt.width());
        assert_eq!(
            content.lines,
            [format!(
                "{}{}",
                t.text(prompt),
                t.muted("Type a message or / for commands")
            )]
        );
    }
    let busy = composer::render(&editor, 60, 9, &t, true, "default");
    assert!(busy.lines[0].contains("Esc to interrupt"));
    editor.insert("12界3456");
    let content = composer::render(&editor, 7, 9, &t, false, "default");
    assert_eq!((content.x, content.y), (6, 1));
    assert_eq!(
        content.lines,
        [
            format!("{}{}", t.text("❯ "), t.text("12界")),
            format!("  {}", t.text("3456"))
        ]
    );
    editor.replace("a\nb\nc\nd\ne".into());
    let content = composer::render(&editor, 10, 9, &t, false, "default");
    assert_eq!((content.x, content.y), (3, 2));
    assert_eq!(
        content.lines,
        ["c", "d", "e"].map(|s| format!("  {}", t.text(s)))
    );
    editor.replace("/ab".into());
    let content = composer::render(&editor, 8, 6, &t, false, "default");
    assert_eq!(
        content.lines,
        [format!("{}{}", t.text("❯ "), t.accent("/ab"))]
    );
}

fn commands() -> Vec<SlashCommand> {
    (0..12)
        .map(|i| SlashCommand {
            name: format!("/cmd{i:02}"),
            description: format!("Option {i}"),
        })
        .collect()
}

#[test]
fn command_picker_filters_and_wraps_without_submitting_the_draft() {
    let mut screen = screen();
    let mut editor = Editor::default();
    let t = Theme { skin: "default" };
    screen.catalog(commands());
    for (query, matches) in [
        ("cmd", 0),
        ("/cmd\n", 0),
        ("/CMD0", 10),
        ("/MD01", 1),
        ("/option", 12),
        ("/cmd01 ", 0),
        ("/unknown", 0),
    ] {
        editor.replace(query.into());
        let rows = screen.palette.rows(&editor, 44, 10, &t);
        if matches == 0 {
            assert!(rows.is_empty(), "{query}");
        } else {
            assert!(rows[0].contains(&format!("1/{matches}")));
        }
    }
    editor.replace("/cmd".into());
    editor.cursor = 1;
    assert!(screen.overlay(&editor, 45, 10, &t).is_empty());
    editor.cursor = 4;
    assert!(matches!(
        press(&mut screen, &mut editor, KeyCode::Enter),
        Action::Submit
    ));
    for (key, index) in [
        (KeyCode::Up, 11),
        (KeyCode::Down, 0),
        (KeyCode::Down, 1),
        (KeyCode::Up, 0),
        (KeyCode::BackTab, 11),
    ] {
        press(&mut screen, &mut editor, key);
        let rows = screen.overlay(&editor, 45, 11, &t);
        assert!(rows[0].contains(&format!(" {}/12 ", index + 1)));
        assert!(
            rows.iter()
                .any(|r| r.contains(&format!("❯ /cmd{index:02}")))
        );
    }
    press(&mut screen, &mut editor, KeyCode::Tab);
    assert_eq!(editor.text, "/cmd11 ");
}

#[test]
fn picker_bounds_keep_the_selected_row_and_borders_visible() {
    let t = Theme { skin: "mint" };
    let mut screen = screen();
    let mut editor = Editor::default();
    screen.catalog(commands());
    editor.insert("/");
    for (w, h, n) in [(14, 6, 0), (15, 2, 0), (15, 3, 3), (36, 7, 7), (48, 12, 10)] {
        let rows = screen.palette.rows(&editor, w, h, &t);
        assert_eq!(rows.len(), n);
        for row in rows {
            assert_eq!(display_width(&row), w, "{row}");
        }
    }
    for _ in 0..6 {
        press(&mut screen, &mut editor, KeyCode::Down);
    }
    let rows = screen.overlay(&editor, 40, 8, &t);
    assert_eq!(rows.len(), 7);
    assert!(rows[1].contains("/cmd04"));
    assert!(rows[3].contains("❯ /cmd06  Option 6"));
    assert!(rows[5].contains("/cmd08"));
    assert!(rows[6].contains("Tab insert"));
    let border = t.border("│");
    let active = t.selected(&format!("{:<38}", " ❯ /cmd06  Option 6"));
    assert_eq!(rows[3], format!("{border}{active}{border}"));
    screen.catalog(vec![SlashCommand {
        name: "/averylongcommand".into(),
        description: "description".into(),
    }]);
    let rows = screen.palette.rows(&editor, 22, 3, &t);
    assert!(rows[1].contains("❯ /averylong…  de…"), "{}", rows[1]);
    assert_eq!(display_width(&rows[1]), 22);
}

#[test]
fn theme_uses_the_selected_palette_and_respects_no_color() {
    for (skin, color) in [
        ("default", "1;38;2;255;215;0"),
        ("light", "1;38;2;134;112;0"),
        ("mint", "1;38;2;100;210;150"),
        ("blue", "1;38;2;100;170;255"),
    ] {
        let t = Theme { skin };
        assert_eq!(t.accent("x"), paint(color, "x"));
        assert_eq!(
            t.selected("x"),
            paint("1;38;2;255;215;0;48;2;51;51;85", "x")
        );
        assert_eq!(t.error("x"), paint("1;38;2;239;83;80", "x"));
        assert_eq!(t.border("x"), paint("38;2;205;127;50", "x"));
        let (text, muted, code) = if skin == "light" {
            ("38;2;43;32;20", "38;2;112;92;68", "36")
        } else {
            ("38;2;255;248;220", "38;2;168;164;152", "38;2;139;203;232")
        };
        assert_eq!(t.text("x"), paint(text, "x"));
        assert_eq!(t.muted("x"), paint(muted, "x"));
        assert_eq!(t.code("x"), paint(code, "x"));
    }
}

#[test]
fn page_keys_move_history_while_unmodified_home_and_end_move_the_cursor() {
    let mut screen = screen();
    let mut editor = Editor::default();
    editor.insert("hello");
    screen.page = 5;
    for (code, expected) in [
        (KeyCode::PageUp, 5),
        (KeyCode::PageUp, 10),
        (KeyCode::PageDown, 5),
        (KeyCode::Home, 5),
        (KeyCode::End, 5),
    ] {
        press(&mut screen, &mut editor, code);
        assert_eq!(screen.history.scroll, expected);
    }
    for (kind, expected) in [
        (MouseEventKind::ScrollDown, 2),
        (MouseEventKind::Moved, 2),
        (MouseEventKind::ScrollUp, 5),
    ] {
        screen.input(
            &mut editor,
            Event::Mouse(MouseEvent {
                kind,
                column: 1,
                row: 1,
                modifiers: KeyModifiers::NONE,
            }),
        );
        assert_eq!(screen.history.scroll, expected);
    }
    screen.key(
        &mut editor,
        KeyEvent::new(KeyCode::Home, KeyModifiers::CONTROL),
    );
    assert_eq!(screen.history.scroll, usize::MAX);
    screen.key(
        &mut editor,
        KeyEvent::new(KeyCode::End, KeyModifiers::CONTROL),
    );
    assert_eq!(screen.history.scroll, 0);
    press(&mut screen, &mut editor, KeyCode::F(1));
    assert_eq!(editor.text, "hello");
    assert!(matches!(
        press(&mut screen, &mut editor, KeyCode::Esc),
        Action::Edit
    ));
    assert_eq!(editor.text, "hello");
    editor.replace(String::new());
    assert!(matches!(
        press(&mut screen, &mut editor, KeyCode::Esc),
        Action::Edit
    ));
    screen.busy(true);
    editor.insert("typing");
    assert!(matches!(
        press(&mut screen, &mut editor, KeyCode::Esc),
        Action::Edit
    ));
    assert_eq!(editor.text, "typing");
    editor.replace(String::new());
    assert!(matches!(
        press(&mut screen, &mut editor, KeyCode::Esc),
        Action::Interrupt
    ));
}

#[test]
fn key_release_and_unrelated_events_do_not_edit_or_submit() {
    let mut display = Display {
        screen: Some(screen()),
        size: Some((80, 18)),
        ..Default::default()
    };
    let mut out = vec![];
    let mut send = |event| display.screen_event(event, &mut out).unwrap();
    let key = |code| Event::Key(KeyEvent::new(code, KeyModifiers::NONE));
    let ctrl = |c| Event::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    let release = KeyEvent::new_with_kind(
        KeyCode::Char('x'),
        KeyModifiers::NONE,
        KeyEventKind::Release,
    );
    assert_eq!(send(Event::Key(release)), None);
    assert_eq!(send(Event::FocusGained), None);
    assert_eq!(send(key(KeyCode::Char('a'))), None);
    for mods in [KeyModifiers::SHIFT, KeyModifiers::ALT] {
        assert_eq!(send(Event::Key(KeyEvent::new(KeyCode::Enter, mods))), None);
    }
    assert_eq!(send(Event::Paste("b".into())), None);
    assert_eq!(send(ctrl('l')), None);
    assert_eq!(send(key(KeyCode::Enter)), Some("a\n\nb".into()));
    assert_eq!(send(ctrl('c')), Some("\u{3}".into()));
    assert_eq!(send(ctrl('q')), Some("/quit".into()));
    assert!(!out.is_empty());
}

#[test]
fn session_and_submission_updates_invalidate_only_the_affected_rows() {
    let mut screen = screen();
    let mut editor = Editor::default();
    let prefs = Preferences::default();
    let t = Theme { skin: "default" };
    let mut out = vec![];
    screen.draw(&mut out, &editor, &prefs, "", 90, 30).unwrap();
    assert!(!screen.header.is_empty());
    screen.session("abc\x1b");
    assert_eq!(screen.welcome.session.as_deref(), Some("abc"));
    assert!(screen.header.is_empty());
    assert!(!screen.previous.is_empty());
    screen.draw(&mut out, &editor, &prefs, "", 90, 30).unwrap();
    assert!(screen.header.iter().any(|s| s.contains("Session: abc")));
    screen.input(&mut editor, Event::Resize(60, 20));
    assert!(screen.previous.is_empty() && screen.header.is_empty());
    assert!(!screen.open_line());
    screen.append("Mercury: hello");
    assert!(screen.open_line());
    editor.insert("world");
    assert_eq!(screen.submit(&mut editor, false), "world");
    assert!(!screen.open_line());
    let rows = screen.history.window(&[], 35, 6, &t);
    assert_eq!(rows.len(), 3);
    assert!(rows[0].contains("hello"));
    assert!(rows[2].contains("world"));
    screen.reset();
    assert!(!screen.show_banner);
    assert!(screen.welcome.session.is_none());
    assert!(screen.history.window(&[], 35, 6, &t).is_empty());
}

#[test]
fn footer_fits_exactly_and_truncates_the_path_before_the_model() {
    let mut screen = screen();
    let mut prefs = Preferences::default();
    let t = Theme { skin: "default" };
    let status = |screen: &Screen, prefs: &Preferences, w| {
        screen.status(w, "Connected to Mercury", prefs, &t)
    };
    assert_eq!(status(&screen, &prefs, 4), "☿ R…");
    assert!(status(&screen, &prefs, 5).contains("─ "));
    for width in 5..120 {
        let line = status(&screen, &prefs, width);
        assert!(display_width(&line) <= width);
        assert_eq!(line.contains("fixture-model"), width >= 25);
        assert_eq!(line.contains("shortcuts"), width >= 51);
    }
    screen.welcome.info.cwd = "/root/path".into();
    let model = std::mem::take(&mut screen.welcome.info.model);
    assert!(status(&screen, &prefs, 29).contains(" │ path"));
    screen.welcome.info.model = model;
    assert!(status(&screen, &prefs, 38).contains(" │ /root/path"));
    screen.welcome.info.model.clear();
    assert!(status(&screen, &prefs, 30).contains("Ready │ /root/path"));
    assert!(!status(&screen, &prefs, 29).contains("/root/path"));
    assert!(
        screen
            .status(30, "Reading the full transcript", &prefs, &t)
            .contains("☿ Reading the …")
    );
    prefs.compact = true;
    assert!(!status(&screen, &prefs, 80).contains("shortcuts"));
    prefs.compact = false;
    prefs.footer = false;
    assert!(!status(&screen, &prefs, 80).contains("shortcuts"));
    screen.history.scroll = 7;
    assert!(status(&screen, &prefs, 80).contains("↓ 7 lines · PgDn"));
    screen.busy(true);
    for (label, verb) in [
        ("Ready", "Working"),
        ("Turn 3", "Working"),
        ("Reading", "Reading"),
    ] {
        assert!(screen.status(90, label, &prefs, &t).contains(verb));
    }
    prefs.verbose = "off".into();
    assert!(screen.status(90, "Reading", &prefs, &t).contains("Working"));
    screen.busy(false);
    assert!(screen.status(90, "Reading", &prefs, &t).contains("Ready"));
}

#[test]
fn narrowing_a_search_clamps_selection_and_accepting_clears_it() {
    let mut screen = screen();
    let mut editor = Editor::default();
    screen.catalog(commands());
    editor.insert("/");
    press(&mut screen, &mut editor, KeyCode::Up);
    editor.replace("/cmd0".into());
    let rows = screen.overlay(&editor, 48, 10, &Theme { skin: "blue" });
    assert!(rows[0].contains("10/10"));
    assert!(rows.iter().any(|row| row.contains("❯ /cmd09")));
    press(&mut screen, &mut editor, KeyCode::Tab);
    assert_eq!(editor.text, "/cmd09 ");
    editor.replace("/".into());
    assert!(matches!(
        press(&mut screen, &mut editor, KeyCode::Enter),
        Action::Submit
    ));
}

#[test]
fn spinner_advances_every_120_ms_and_wraps() {
    for (ms, expected) in [(0, '⠋'), (119, '⠋'), (120, '⠙'), (1199, '⠏'), (1200, '⠋')] {
        assert_eq!(spinner(Duration::from_millis(ms)), expected);
    }
}

#[test]
fn control_navigation_does_not_accept_a_palette_entry() {
    let mut screen = screen();
    let mut editor = Editor::default();
    editor.insert("/");
    screen.key(
        &mut editor,
        KeyEvent::new(KeyCode::Down, KeyModifiers::CONTROL),
    );
    assert!(matches!(
        press(&mut screen, &mut editor, KeyCode::Enter),
        Action::Submit
    ));
}

#[test]
fn resize_reserves_status_and_cursor_space_after_the_last_reply() {
    let mut screen = screen();
    let mut editor = Editor::default();
    let prefs = Preferences::default();
    let mut out = vec![];
    screen
        .draw(&mut out, &editor, &prefs, "Ready", 90, 30)
        .unwrap();
    assert_eq!(screen.size, (89, 30));
    screen
        .draw(&mut out, &editor, &prefs, "Ready", 12, 6)
        .unwrap();
    assert_eq!(screen.header.len(), 2);
    screen.reset();
    screen.append("Mercury: hello\n");
    for (h, blank) in [(2, false), (3, false), (7, false), (8, false), (9, true)] {
        out.clear();
        screen
            .draw(&mut out, &editor, &prefs, "Ready", 40, h)
            .unwrap();
        assert!(screen.header.is_empty());
        let last = screen.previous.last().unwrap();
        assert_eq!(last.contains("Ready"), h > 2);
        assert_eq!(last.contains("❯"), h <= 2);
        if h > 3 {
            screen.append("one\ntwo\nthree\nfour\nfive\nsix\nseven\n");
            screen
                .draw(&mut out, &editor, &prefs, "Ready", 40, h)
                .unwrap();
            let at = usize::from(h) - 3;
            assert_eq!(screen.previous[at].is_empty(), blank);
            assert!(screen.previous[at - usize::from(blank)].contains("seven"));
        }
    }
    editor.insert("a\n界");
    out.clear();
    screen
        .draw(&mut out, &editor, &prefs, "Ready", 40, 9)
        .unwrap();
    let mut vt = vt100::Parser::new(9, 40, 0);
    vt.process(&out);
    assert_eq!(vt.screen().cursor_position(), (7, 4));
}
