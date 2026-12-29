//! In-place, keyboard-driven setup. Keep normal scrollback for completed steps.
use crate::banner::short;
use anyhow::{Result, bail};
use crossterm::{
    cursor,
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    execute, terminal,
};
use std::io::{self, Write};

pub(super) type Item<'a> = (&'a str, &'a str, &'a str);

struct Raw;
impl Drop for Raw {
    fn drop(&mut self) {
        let _ = execute!(io::stderr(), cursor::Show);
        let _ = terminal::disable_raw_mode();
    }
}

struct Menu<'a> {
    title: &'a str,
    items: &'a [Item<'a>],
    index: usize,
    query: String,
    matches: Vec<usize>,
}

impl<'a> Menu<'a> {
    fn new(title: &'a str, items: &'a [Item<'a>], index: usize) -> Self {
        Self {
            title,
            items,
            index,
            query: String::new(),
            matches: (0..items.len()).collect(),
        }
    }
    fn filter(&mut self) {
        let q = self.query.to_ascii_lowercase();
        let number = q.parse::<usize>().ok();
        self.matches = (0..self.items.len())
            .filter(|&i| {
                if let Some(n) = number {
                    return i + 1 == n;
                }
                let (name, _, id) = self.items[i];
                name.to_ascii_lowercase().contains(&q) || id.to_ascii_lowercase().contains(&q)
            })
            .collect();
        self.index = 0;
    }
    fn key(&mut self, code: KeyCode) -> Option<usize> {
        let len = self.matches.len().max(1);
        match code {
            KeyCode::Enter => return self.matches.get(self.index).copied(),
            KeyCode::Up => self.index = (self.index + len - 1) % len,
            KeyCode::Down => self.index = (self.index + 1) % len,
            KeyCode::Home => self.index = 0,
            KeyCode::End => self.index = len - 1,
            KeyCode::PageUp => self.index = self.index.saturating_sub(8),
            KeyCode::PageDown => self.index = (self.index + 8).min(len - 1),
            KeyCode::Backspace => {
                self.query.pop();
                self.filter();
            }
            KeyCode::Char(c) if !c.is_control() && self.query.len() < 48 => {
                self.query.push(c);
                self.filter();
            }
            _ => {}
        }
        None
    }

    fn item_text(&self, i: usize, selected: bool, w: usize) -> String {
        let (title, hint, _) = self.items[i];
        let caret = if selected { '❯' } else { ' ' };
        let text = if hint.is_empty() && w >= 46 {
            format!("  {caret} {:2}  {title}", i + 1)
        } else if w >= 46 {
            format!("  {caret} {:2}  {title:20}  {hint}", i + 1)
        } else if w >= 32 && hint == "Key detected" {
            format!("{caret} {:2} {title} · Key set", i + 1)
        } else {
            format!("{caret} {:2} {title}", i + 1)
        };
        short(text.trim_end(), w)
    }

    fn lines(&self, w: usize, h: usize) -> Vec<String> {
        let count = self.matches.len();
        let take = h.saturating_sub(5).clamp(1, 14);
        let start = self
            .index
            .saturating_sub(take / 2)
            .min(count.saturating_sub(take));
        let mut rows = vec![];
        if h >= 4 {
            let position = if count == 0 { 0 } else { self.index + 1 };
            let filter = if self.query.is_empty() {
                String::new()
            } else {
                format!("  / {}", self.query)
            };
            rows.push(short(
                &format!("  {}  ·  {position}/{count}{filter}", self.title),
                w,
            ));
        }
        if count == 0 {
            rows.push(short("  No matches. Use Backspace to edit.", w));
        }
        for &i in self.matches.iter().skip(start).take(take) {
            let selected = Some(&i) == self.matches.get(self.index);
            let text = self.item_text(i, selected, w);
            rows.push(if selected && std::env::var_os("NO_COLOR").is_none() {
                format!("\x1b[1;38;2;255;215;0m{text}\x1b[0m")
            } else {
                text
            });
        }
        if h >= 4 {
            rows.push(short(
                if w >= 60 {
                    "  ↑↓ move   Type name or number   Enter select   Esc cancel"
                } else {
                    "  ↑↓ move  Enter select  Esc cancel"
                },
                w,
            ));
        }
        rows
    }
}

struct PasteGuard<W: Write>(W);
impl<W: Write> Drop for PasteGuard<W> {
    fn drop(&mut self) {
        let _ = execute!(self.0, event::DisableBracketedPaste);
    }
}

fn read_secret(mut next: impl FnMut() -> io::Result<Event>) -> Result<String> {
    let mut value = String::new();
    loop {
        match next()? {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Enter => break,
                KeyCode::Esc => bail!("Setup cancelled"),
                KeyCode::Backspace => {
                    value.pop();
                }
                KeyCode::Char('c' | 'd') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    bail!("Setup cancelled")
                }
                KeyCode::Char(c)
                    if !k.modifiers.contains(KeyModifiers::CONTROL) && !c.is_control() =>
                {
                    value.push(c)
                }
                _ => {}
            },
            Event::Paste(s) => value.push_str(s.trim()),
            _ => {}
        }
        anyhow::ensure!(value.len() <= 16384, "Credential too long");
    }
    Ok(value)
}

/// Read a credential without echo, clipboard writes or command history.
pub(super) fn secret(label: &str) -> Result<String> {
    terminal::enable_raw_mode()?;
    let raw = Raw;
    let paste = PasteGuard(io::stderr());
    execute!(io::stderr(), event::EnableBracketedPaste)?;
    eprint!("  {label} (hidden)  ›  ");
    io::stderr().flush()?;
    let value = read_secret(event::read)?;
    drop(paste);
    drop(raw);
    eprintln!();
    anyhow::ensure!(!value.contains(char::is_control), "Invalid credential");
    Ok(value.trim().to_owned())
}

fn erase(out: &mut impl Write, rows: usize) -> io::Result<()> {
    if rows > 1 {
        write!(out, "\x1b[{}A", rows - 1)?;
    }
    write!(out, "\r\x1b[J")
}

fn cancelled(key: event::KeyEvent) -> bool {
    key.code == KeyCode::Esc
        || (key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'd')))
}

fn selection(answer: &str, count: usize) -> Option<usize> {
    let n = answer.parse::<usize>().ok()?;
    (1..=count).contains(&n).then(|| n - 1)
}

fn numbered_menu(term: Option<&str>) -> bool {
    term == Some("dumb")
}

pub(super) fn choose(title: &str, items: &[Item<'_>], initial: usize) -> Result<usize> {
    if numbered_menu(std::env::var("TERM").ok().as_deref()) {
        eprintln!("  {title}");
        for (i, (name, hint, _)) in items.iter().enumerate() {
            eprintln!("  {:2}  {name}  {hint}", i + 1);
        }
        loop {
            let answer = super::ask(&format!("{title} [{}]", initial + 1))?;
            if answer.is_empty() {
                return Ok(initial);
            }
            if let Some(i) = selection(&answer, items.len()) {
                return Ok(i);
            }
            eprintln!("  Choose 1–{}.", items.len());
        }
    }
    terminal::enable_raw_mode()?;
    let raw = Raw;
    let mut out = io::stderr().lock();
    execute!(out, cursor::Hide)?;
    let mut menu = Menu::new(title, items, initial);
    let mut previous = 0;
    let index = loop {
        let (w, h) = terminal::size().unwrap_or((80, 24));
        let rows = menu.lines(w.saturating_sub(1) as usize, h as usize);
        erase(&mut out, previous)?;
        write!(out, "{}", rows.join("\r\n"))?;
        previous = rows.len();
        out.flush()?;
        let Event::Key(key) = event::read()? else {
            continue;
        };
        if key.kind == KeyEventKind::Release {
            continue;
        }
        if cancelled(key) {
            erase(&mut out, previous)?;
            bail!("Setup cancelled. Preferences unchanged.");
        }
        if let Some(i) = menu.key(key.code) {
            break i;
        }
    };
    erase(&mut out, previous)?;
    drop(out);
    drop(raw);
    eprintln!("  {title}  ·  {}\n", items[index].0);
    Ok(index)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn page_navigation_and_filtering_keep_the_original_selection_index() {
        use KeyCode::*;
        let mut items = [("Gateway", "", "gateway"); 20];
        items[8] = ("Alpha", "Key detected", "custom");
        let mut menu = super::Menu::new("Provider", &items, 0);
        for (code, index) in [
            (PageDown, 8),
            (PageDown, 16),
            (PageDown, 19),
            (PageUp, 11),
            (Home, 0),
            (PageUp, 0),
            (End, 19),
            (Down, 0),
            (Up, 19),
        ] {
            assert_eq!(menu.key(code), None);
            assert_eq!(menu.key(Enter), Some(index));
        }
        menu.key(Char('9'));
        assert_eq!(menu.key(Enter), Some(8));
        assert_eq!(menu.lines(60, 4).len(), 3);
        assert!(menu.lines(60, 4).last().unwrap().contains("number"));
        assert!(!menu.lines(59, 4).last().unwrap().contains("number"));
        menu.key(Backspace);
        for c in "AlPhA".chars() {
            menu.key(Char(c));
        }
        assert_eq!(menu.key(Enter), Some(8));
        menu.key(Char('z'));
        assert_eq!(menu.key(Enter), None);
        assert!(menu.lines(48, 4)[1].contains("No matches"));
        menu.key(Char('\n'));
        assert_eq!(menu.query, "AlPhAz");
        for _ in 0..50 {
            menu.key(Char('a'));
        }
        assert_eq!(menu.query.len(), 48);
    }

    #[test]
    fn key_detection_is_visible_only_when_the_row_has_space() {
        let items = [("Alpha", "Key detected", "id"), ("Other", "", "other")];
        let menu = Menu::new("Title", &items, 0);
        assert_eq!(menu.item_text(0, true, 31), "❯  1 Alpha");
        assert_eq!(menu.item_text(0, true, 32), "❯  1 Alpha · Key set");
        assert!(menu.item_text(0, true, 45).ends_with("Key set"));
        assert!(menu.item_text(0, true, 46).ends_with("Key detected"));
        assert_eq!(menu.item_text(1, false, 46), "     2  Other");
        assert_eq!(menu.lines(32, 3).len(), 1);
    }

    #[test]
    fn move_filter_and_enter_require_a_real_match() {
        let items = [
            ("Gateway", "", ""),
            ("OpenRouter", "Key detected", "openrouter"),
            ("Google AI Studio", "", "gemini"),
        ];
        let mut menu = Menu::new("Provider", &items, 0);
        menu.key(KeyCode::Up);
        assert_eq!(menu.key(KeyCode::Enter), Some(2));
        menu.key(KeyCode::Down);
        assert_eq!(menu.key(KeyCode::Enter), Some(0));
        for c in "GEMINI".chars() {
            menu.key(KeyCode::Char(c));
        }
        assert_eq!(menu.key(KeyCode::Enter), Some(2));
        menu.key(KeyCode::Char('z'));
        assert_eq!(menu.key(KeyCode::Enter), None);
        menu.key(KeyCode::Backspace);
        assert_eq!(menu.key(KeyCode::Enter), Some(2));
    }
    #[test]
    fn input_filters_release_and_control_keys_and_handles_bracketed_paste() {
        use KeyCode::*;
        let key = |c| event::KeyEvent::new(c, KeyModifiers::NONE);
        let ctrl = |c| event::KeyEvent::new(Char(c), KeyModifiers::CONTROL);
        let mut released = key(Char('x'));
        released.kind = KeyEventKind::Release;
        let mut events = [
            Event::Key(released),
            Event::Key(key(Char('c'))),
            Event::Key(key(Char('x'))),
            Event::Key(key(Backspace)),
            Event::Key(ctrl('a')),
            Event::Key(key(Char('\n'))),
            Event::Paste("  abc  ".into()),
            Event::Key(key(Enter)),
        ]
        .into_iter();
        assert_eq!(read_secret(|| Ok(events.next().unwrap())).unwrap(), "cabc");
        for k in [key(Esc), ctrl('c'), ctrl('d')] {
            assert!(cancelled(k));
            let mut input = [Event::Key(k), Event::Key(key(Enter))].into_iter();
            assert!(read_secret(|| Ok(input.next().unwrap())).is_err());
        }
        assert!(!cancelled(key(Char('c'))));
        assert!(!cancelled(ctrl('a')));
        let mut out = Vec::new();
        drop(PasteGuard(&mut out));
        assert_eq!(out, b"\x1b[?2004l");
    }

    #[test]
    fn narrow_menus_center_and_mark_the_selected_item() {
        let items = [("item", "", "id"); 12];
        let mut menu = Menu::new("Profile", &items, 5);
        let lines = menu.lines(48, 9);
        assert!(lines[0].contains("6/12"));
        assert!(lines[1].contains(" 4  item"));
        assert!(lines[3].contains("❯  6  item"));
        assert!(!lines[1].contains("\x1b["));
        menu.key(KeyCode::Char('z'));
        assert!(menu.lines(48, 9)[0].contains("0/0"));
        for (rows, expected) in [(1, "\r\x1b[J"), (3, "\x1b[2A\r\x1b[J")] {
            let mut out = Vec::new();
            erase(&mut out, rows).unwrap();
            assert_eq!(out, expected.as_bytes());
        }
        assert_eq!(
            lines[3].contains("\x1b["),
            std::env::var_os("NO_COLOR").is_none()
        );
        assert!(numbered_menu(Some("dumb")));
        assert!(!numbered_menu(None));
        assert!(!numbered_menu(Some("xterm-256color")));
        assert_eq!(selection("2", 2), Some(1));
        assert_eq!(selection("0", 2), None);
        assert_eq!(selection("3", 2), None);
    }

    #[test]
    fn numbered_selection_scrolls_and_fits() {
        let items = [("Name", "", ""); 34];
        let mut menu = Menu::new("Provider", &items, 0);
        menu.key(KeyCode::Char('3'));
        menu.key(KeyCode::Char('2'));
        assert_eq!(menu.key(KeyCode::Enter), Some(31));
        menu.key(KeyCode::Backspace);
        menu.key(KeyCode::Backspace);
        menu.key(KeyCode::End);
        let rows = menu.lines(36, 7);
        assert!(rows.len() < 7);
        assert!(rows.join("").contains("34 Name"));
    }
}
