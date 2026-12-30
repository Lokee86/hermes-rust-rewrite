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
