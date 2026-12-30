//! Native full-screen terminal. Only trusted layout code emits control sequences.
//! The gateway event loop and the inline terminal share the same draft and actions.
mod composer;
mod palette;
#[cfg(test)]
mod tests;
mod transcript;

use super::{
    Action, Display, Editor, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, SlashCommand,
    Write, clean, clip, io, paint,
};
use crate::{
    banner::{Info, Welcome, short},
    display::Display as Preferences,
};
use crossterm::event::MouseEventKind;
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

fn spinner(elapsed: Duration) -> char {
    const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    FRAMES[(elapsed.as_millis() / 120 % FRAMES.len() as u128) as usize]
}

struct Theme<'a> {
    skin: &'a str,
}
impl Theme<'_> {
    fn accent(&self, text: &str) -> String {
        paint(
            match self.skin {
                "light" => "1;38;2;134;112;0",
                "blue" => "1;38;2;100;170;255",
                "mint" => "1;38;2;100;210;150",
                _ => "1;38;2;255;215;0",
            },
            text,
        )
    }
    fn text(&self, text: &str) -> String {
        paint(
            if self.skin == "light" {
                "38;2;43;32;20"
            } else {
                "38;2;255;248;220"
            },
            text,
        )
    }
    fn muted(&self, text: &str) -> String {
        paint(
            if self.skin == "light" {
                "38;2;112;92;68"
            } else {
                "38;2;168;164;152"
            },
            text,
        )
    }
    fn selected(&self, text: &str) -> String {
        paint("1;38;2;255;215;0;48;2;51;51;85", text)
    }
    fn border(&self, text: &str) -> String {
        paint("38;2;205;127;50", text)
    }
    fn code(&self, text: &str) -> String {
        paint(
            if self.skin == "light" {
                "36"
            } else {
                "38;2;139;203;232"
            },
            text,
        )
    }
    fn error(&self, text: &str) -> String {
        paint("1;38;2;239;83;80", text)
    }
}

pub(super) struct Screen {
    welcome: Welcome,
    header: Vec<String>,
    palette: palette::Palette,
    history: transcript::Transcript,
    previous: Vec<String>,
    size: (usize, usize),
    started: Option<Instant>,
    show_banner: bool,
    page: usize,
}

impl Screen {
    pub fn new(info: Info, profile: &str, session: Option<&str>) -> Self {
        Self {
            welcome: Welcome {
                info,
                profile: clean(profile),
                session: session.map(clean),
                expanded: [true, false, false],
            },
            header: vec![],
            palette: Default::default(),
            history: Default::default(),
            previous: vec![],
            size: (0, 0),
            started: None,
            show_banner: true,
            page: 1,
        }
    }
    pub fn catalog(&mut self, commands: Vec<SlashCommand>) {
        self.palette.replace(commands);
    }
    pub fn session(&mut self, id: &str) {
        self.welcome.session = Some(clean(id));
        self.header.clear();
    }
    pub fn busy(&mut self, running: bool) {
        if running {
            self.started.get_or_insert_with(Instant::now);
        } else {
            self.started = None;
        }
    }
    pub fn invalidate(&mut self) {
        self.previous.clear();
        self.header.clear();
    }
    pub fn reset(&mut self) {
        self.history = Default::default();
        self.show_banner = false;
        self.welcome.session = None;
        self.invalidate();
    }
    pub fn open_line(&self) -> bool {
        self.history.open()
    }
    pub fn append(&mut self, text: &str) {
        self.history.append(text);
    }
    fn key(&mut self, editor: &mut Editor, key: KeyEvent) -> Action {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::PageUp => self.history.scroll_by(self.page as isize),
            KeyCode::PageDown => self.history.scroll_by(-(self.page as isize)),
            KeyCode::Home if control => self.history.scroll = usize::MAX,
            KeyCode::End if control => self.history.scroll = 0,
            KeyCode::F(i @ 2..=4) => {
                let expanded = &mut self.welcome.expanded[usize::from(i - 2)];
                *expanded = !*expanded;
                self.show_banner = true;
                self.header.clear();
                self.history.scroll = usize::MAX;
            }
            KeyCode::F(1) if editor.text.is_empty() => editor.insert("/"),
            KeyCode::Esc if editor.text == "?" => editor.replace(String::new()),
            KeyCode::Esc if editor.text.is_empty() && self.started.is_some() => {
                return Action::Interrupt;
            }
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::ALT.union(KeyModifiers::SHIFT)) =>
            {
                editor.insert("\n");
                self.palette.clear();
            }
            _ if control => {
                self.palette.clear();
                return editor.key(key);
            }
            _ if self.palette.handle(editor, key.code) => {}
            _ => return editor.key(key),
        }
        Action::Edit
    }

    fn input(&mut self, editor: &mut Editor, event: Event) -> Action {
        match event {
            Event::Key(key) if key.kind != KeyEventKind::Release => return self.key(editor, key),
            Event::Paste(text) => {
                self.palette.clear();
                editor.insert(&text);
            }
            Event::Resize(_, _) => self.invalidate(),
            Event::Mouse(mouse) => match mouse.kind {
                MouseEventKind::ScrollUp => self.history.scroll_by(3),
                MouseEventKind::ScrollDown => self.history.scroll_by(-3),
                _ => {}
            },
            _ => {}
        }
        Action::Edit
    }

    fn submit(&mut self, editor: &mut Editor, stamped: bool) -> String {
        let line = editor.submit();
        self.palette.clear();
        self.history.scroll = 0;
        if line.trim().is_empty() {
            return line;
        }
        if self.open_line() {
            self.append("\n");
        }
        let time = if stamped {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            format!("{} ", crate::display::timestamp(now.as_secs()))
        } else {
            String::new()
        };
        self.append(&format!("❯ {time}{line}\n"));
        line
    }

    fn status(&self, width: usize, status: &str, prefs: &Preferences, t: &Theme) -> String {
        let label = if matches!(status, "" | "Connected to Mercury") || prefs.verbose == "off" {
            "Ready"
        } else {
            status
        };
        let activity = if let Some(start) = self.started {
            let elapsed = start.elapsed();
            let frame = spinner(elapsed);
            let verb = if label == "Ready" || label.starts_with("Turn ") {
                "Working"
            } else {
                label
            };
            format!("{frame} {verb} {}s", elapsed.as_secs())
        } else {
            format!("☿ {label}")
        };
        let model = self
            .welcome
            .info
            .model
            .rsplit('/')
            .next()
            .unwrap_or_default();
        let mut value = short(&activity, width.saturating_sub(2).min((width / 2).max(12)));
        let cwd = &self.welcome.info.cwd;
        let directory = if cwd.width() > width / 3 {
            std::path::Path::new(cwd)
                .file_name()
                .and_then(|part| part.to_str())
                .unwrap_or(cwd)
        } else {
            cwd
        };
        for part in [model, directory] {
            if !part.is_empty() && value.width() + part.width() + 5 <= width {
                value.push_str(" │ ");
                value.push_str(part);
            }
        }
        let right = if self.history.scroll > 0 {
            format!("↓ {} lines · PgDn", self.history.scroll)
        } else if prefs.footer && !prefs.compact {
            "? shortcuts · / commands".into()
        } else {
            String::new()
        };
        if width < 5 {
            return short(&activity, width);
        }
        let gap = width.saturating_sub(2 + value.width() + right.width());
        let suffix = if gap >= 2 {
            format!("{}{}", " ".repeat(gap), t.muted(&right))
        } else {
            String::new()
        };
        format!("{}{}{}", t.border("─ "), t.accent(&value), suffix)
    }

    pub(super) fn draw(
        &mut self,
        out: &mut impl Write,
        editor: &Editor,
        prefs: &Preferences,
        status: &str,
        w: u16,
        h: u16,
    ) -> io::Result<()> {
        let width = usize::from(w.saturating_sub(1).max(1));
        let height = usize::from(h.max(1));
        if self.size != (width, height) {
            self.size = (width, height);
            self.invalidate();
        }
        let theme = Theme { skin: &prefs.skin };
        let draft = composer::render(
            editor,
            width,
            height,
            &theme,
            self.started.is_some(),
            &self.welcome.profile,
        );
        let bar = prefs.statusbar != "off" && height > 2;
        let available = height.saturating_sub(draft.lines.len() + usize::from(bar));
        let body_width = width.saturating_sub(1).max(1);
        if self.show_banner && self.header.is_empty() {
            self.header = self.welcome.rows(body_width, height.saturating_sub(3));
        }
        let body_height = available.saturating_sub(usize::from(available > 6));
        let mut pane = self
            .history
            .window(&self.header, body_width, body_height, &theme);
        pane.resize(available, String::new());
        self.page = available.saturating_sub(2).max(1);
        let overlay = self.overlay(editor, width, available, &theme);
        pane.truncate(available.saturating_sub(overlay.len()));
        pane.extend(overlay);
        if bar && prefs.statusbar == "top" {
            pane.push(self.status(width, status, prefs, &theme));
        }
        let cursor = (draft.x, pane.len() + draft.y);
        pane.extend(draft.lines);
        if bar && prefs.statusbar == "bottom" {
            pane.push(self.status(width, status, prefs, &theme));
        }
        self.flush(out, pane, cursor)
    }

    fn overlay(
        &self,
        editor: &Editor,
        width: usize,
        available: usize,
        theme: &Theme,
    ) -> Vec<String> {
        if editor.text == "?" {
            return [
                "Keyboard shortcuts",
                "↑↓  History / select command    Tab  Insert",
                "PgUp / PgDn  Scroll    Ctrl+End  Latest",
                "Alt+Enter  New line    Ctrl+P  Commands",
                "Esc  Dismiss / interrupt    Ctrl+Q  Quit",
            ]
            .into_iter()
            .take(available)
            .map(|row| theme.muted(&short(row, width)))
            .collect();
        }
        self.palette
            .rows(editor, width, available.saturating_sub(1), theme)
    }

    // Paint only changed rows, with absolute addressing so a wide glyph, an
    // interrupted frame or a resize cannot shift subsequent updates.
    fn flush(
        &mut self,
        out: &mut impl Write,
        pane: Vec<String>,
        cursor: (usize, usize),
    ) -> io::Result<()> {
        let mut bytes = Vec::new();
        for (i, row) in pane.iter().enumerate() {
            if self.previous.get(i) != Some(row) {
                if bytes.is_empty() {
                    write!(bytes, "\x1b[?25l")?;
                }
                write!(bytes, "\x1b[{};1H\x1b[2K{row}", i + 1)?;
            }
        }
        write!(bytes, "\x1b[{};{}H\x1b[?25h", cursor.1 + 1, cursor.0 + 1)?;
        out.write_all(&bytes)?;
        out.flush()?;
        self.previous = pane;
        Ok(())
    }
}

impl Display {
    pub(super) fn screen_event(
        &mut self,
        event: Event,
        out: &mut impl Write,
    ) -> io::Result<Option<String>> {
        let screen = self.screen.as_mut().expect("screen event while active");
        let line = match screen.input(&mut self.editor, event) {
            Action::Submit => Some(screen.submit(&mut self.editor, self.prefs.timestamps)),
            Action::Interrupt => Some("\u{3}".into()),
            Action::Quit => Some("/quit".into()),
            Action::Clear => {
                screen.invalidate();
                None
            }
            Action::Edit => None,
        };
        self.draw(out)?;
        Ok(line)
    }
}
